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
//   预热(lib.rs setup), 会话循环只复用。crate 层同一模型同时只允许一条活跃流
//   (第二条开启直接报错), 所以 live 会话再套一层流租约(STREAM_LEASE)串行:
//   两段连按时 B 段在租约上排队, 排队期间照常收音频, 拿到后一次喂入;
//   排队期间已松手则直接整段推理。在飞会话登记在 IN_FLIGHT(按 gen 可被 Esc 打断)。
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

/// 流租约(进程级并发保护, 同 MODEL/RERUN_MODEL 判例——域内机制, 非会话状态):
/// 串行守卫 live 会话对 live 模型的整条流。crate 层同一模型同时只允许一条活跃流,
/// 第二条 session.stream() 直接报 "model busy" 不排队——2026-12-13 真机: 上一条
/// 松手后还在追积压的 30~100 秒里, 新按下的录音整段开启失败(99.9s 录音蒸发)。
/// 现在后来者在租约上排队, 等的同时照常收音频, 拿到后一次喂入。
static STREAM_LEASE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn stream_lease() -> &'static tokio::sync::Mutex<()> {
    STREAM_LEASE.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// 在飞会话登记(进程级, 同上判例): 当前持有流租约、正在算的那条会话的
/// (gen, 取消令牌)。令牌随会话新建(不复用上一条的取消态); 登记/注销按 gen
/// 对账。Esc 中止经 abort_in_flight 按 gen 精确命中——只打断被取消的那条,
/// 不误伤排队等租约时正在算的前一条。
struct InFlight {
    gen: u64,
    token: transcribe_cpp::CancelToken,
}

static IN_FLIGHT: Mutex<Option<InFlight>> = Mutex::new(None);

/// 进入在飞(拿到流租约后调用), 返回本会话的令牌; Drop 时注销登记。
struct InFlightGuard {
    gen: u64,
    token: transcribe_cpp::CancelToken,
}

impl InFlightGuard {
    fn enter(gen: u64) -> Self {
        let token = transcribe_cpp::CancelToken::new();
        *IN_FLIGHT.lock().unwrap() = Some(InFlight { gen, token: token.clone() });
        InFlightGuard { gen, token }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut g = IN_FLIGHT.lock().unwrap();
        if g.as_ref().is_some_and(|f| f.gen == self.gen) {
            *g = None;
        }
    }
}

/// 外部打断一条在飞会话(Esc 取消录音): 置位它的取消令牌——引擎循环阻塞在
/// feed() 的同步计算里时收不到 Abort 命令, 令牌在解码步之间被轮询到即返回
/// ABORTED。gen 不是当前在飞的那条(它还在等租约, 或已算完)= no-op。
pub fn abort_in_flight(gen: u64) {
    if let Some(f) = IN_FLIGHT.lock().unwrap().as_ref() {
        if f.gen == gen {
            f.token.cancel();
        }
    }
}

/// 等流租约期间持续收音频(与具体租约来源无关, 可单测):
/// Ok(finishing) = 拿到租约, finishing 表示等待期间用户已松手;
/// Err(()) = 收到 Abort 或通道关闭(会话被取消, 不结算)。
async fn wait_lease_draining<'a>(
    lease: &'a tokio::sync::Mutex<()>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Cmd>,
    pending: &mut Vec<f32>,
    finishing: &mut bool,
) -> Result<tokio::sync::MutexGuard<'a, ()>, ()> {
    let fut = lease.lock();
    tokio::pin!(fut);
    loop {
        tokio::select! {
            g = &mut fut => return Ok(g),
            cmd = rx.recv() => match cmd {
                Some(Cmd::Feed(bytes)) => pending.extend(i16le_to_f32(&bytes)),
                Some(Cmd::Finish) => *finishing = true,
                Some(Cmd::Abort) | None => return Err(()),
            },
        }
    }
}

/// drain_queued 的结果
#[derive(Debug, PartialEq, Eq)]
enum Drain {
    /// 通道暂时无命令(会话继续)
    Open,
    /// 收到 Finish(按序它是最后一条, 其后不再有音频)
    Finish,
    /// 收到 Abort
    Aborted,
}

/// 把通道里此刻已排队的命令一次性抽干(不等待): 积压的音频合并成一拍。
fn drain_queued(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Cmd>, pending: &mut Vec<f32>) -> Drain {
    while let Ok(cmd) = rx.try_recv() {
        match cmd {
            Cmd::Feed(bytes) => pending.extend(i16le_to_f32(&bytes)),
            Cmd::Finish => return Drain::Finish,
            Cmd::Abort => return Drain::Aborted,
        }
    }
    Drain::Open
}

/// 中止: 不结算(契约: Abort 丢弃), 打断在飞计算, 流随 drop 归还(crate 租约随之释放)。
fn abandon(token: &transcribe_cpp::CancelToken, stream: transcribe_cpp::Stream<'_>, why: &str) {
    token.cancel();
    drop(stream);
    crate::log::elog(&format!("[native] 会话中止({why}), 在飞计算已打断"));
}

fn is_aborted(e: &transcribe_cpp::Error) -> bool {
    matches!(e, transcribe_cpp::Error::Aborted { .. })
}

/// session.run() 的保守音频上限: 引擎自报的输入上限(effective_max_audio_ms)与此值取小;
/// 引擎未报(0)时取此值。超过则不走整段一次推理, 退回流式大步喂入+finalize。
const RUN_WHOLE_MAX_MS: i64 = 180_000;

fn run_whole_limit_secs(session: &transcribe_cpp::Session) -> f64 {
    let reported = session.limits().map(|l| l.effective_max_audio_ms).unwrap_or(0);
    let ms = if reported > 0 { reported.min(RUN_WHOLE_MAX_MS) } else { RUN_WHOLE_MAX_MS };
    ms as f64 / 1000.0
}

/// 整段一次性推理(session.run): 手里已有完整音频时的最快路径——E1 实测比流式
/// 喂入快 8-11×(26s 音频 ~1.5s), 终态与流式逐字一致。恰好一次结算; 被取消
/// (取消令牌在飞期间被置位)则与流式路径同一契约: 只记日志, 不结算。
/// `tag` 进日志与错误文案(重转 / 排队期已松手 两种来源共用)。
fn run_whole<E: Fn(AsrEvent)>(
    session: &mut transcribe_cpp::Session,
    pcm: &[f32],
    opts: &transcribe_cpp::RunOptions,
    emit: &E,
    tag: &str,
) {
    let t0 = std::time::Instant::now();
    match session.run(pcm, opts) {
        Ok(t) => {
            let text = t.text.trim().to_string();
            crate::log::elog(&format!(
                "[native] {tag} {}s 音频 耗时{}ms 字数{}",
                pcm.len() as f32 / 16000.0,
                t0.elapsed().as_millis(),
                text.chars().count()
            ));
            settle(emit, &text);
        }
        Err(e) if is_aborted(&e) => {
            crate::log::elog(&format!("[native] {tag} 已取消(Abort), 不结算"));
        }
        Err(e) => emit(AsrEvent::Error(format!("{tag}转写失败: {e}"))),
    }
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
    async fn run(self, ctx: EngineCtx, mut rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>, emit: E) {
        // 模型/会话准备(同步, 专用 runtime 线程——同 zhipu 同步形态判例)
        let path = std::path::PathBuf::from(&ctx.model_path);
        let model = match if ctx.rerun { acquire_rerun(&path) } else { acquire(&path) } {
            Ok(m) => m,
            Err(e) => {
                emit(AsrEvent::Error(e));
                return;
            }
        };
        let run_opts = transcribe_cpp::RunOptions {
            language: ctx.language.clone(),
            vocabulary: ctx.hotwords.clone(),
            ..Default::default()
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
            let mut session = match model.session() {
                Ok(s) => s,
                Err(e) => {
                    emit(AsrEvent::Error(format!("引擎会话创建失败: {e}")));
                    return;
                }
            };
            run_whole(&mut session, &pcm, &run_opts, &emit, "重转整段");
            return;
        }

        // ── 等流租约: 上一条还在追积压时, 本条的录音不能堵——等的同时照常收音频 ──
        let mut pending: Vec<f32> = Vec::new(); // 自上拍起新增 PCM(增量推流); 此刻=等租约期间攒下的
        let mut released_while_waiting = false;
        let _lease = match wait_lease_draining(stream_lease(), &mut rx, &mut pending, &mut released_while_waiting).await {
            Ok(g) => g,
            Err(()) => {
                crate::log::elog("[native] 会话中止(Abort, 等待流租约期间)");
                return; // 不结算(契约: Abort 丢弃)
            }
        };
        // 拿到租约的同一瞬间, 通道里可能已经排着命令(等待用的 select! 先命中租约分支时,
        // 它们不会被上面那轮消费)。这里补抽一次: Abort 立即退出; Finish 记为"等待期间
        // 已松手"; 音频并入 pending——否则下面"已松手走整段推理"的判断会漏掉这一拍。
        match drain_queued(&mut rx, &mut pending) {
            Drain::Open => {}
            Drain::Finish => released_while_waiting = true,
            Drain::Aborted => {
                crate::log::elog("[native] 会话中止(Abort, 拿到流租约的同一瞬间)");
                return; // 不结算(契约: Abort 丢弃)
            }
        }
        let mut session = match model.session() {
            Ok(s) => s,
            Err(e) => {
                emit(AsrEvent::Error(format!("引擎会话创建失败: {e}")));
                return;
            }
        };
        // 令牌装 session 并登记在飞(租约在手, 从这里起本会话是唯一在算的那条)。
        // 流借用 session 期间令牌持续有效(guard 活到函数结束)。
        let guard = InFlightGuard::enter(ctx.gen);
        let _ = session.set_cancel_token(&guard.token);

        // 等租约期间用户已松手: 手里已是完整音频——整段一次推理最快(与重转同路径);
        // 超过安全上限才退回流式大步喂入+finalize。
        if released_while_waiting && pending.is_empty() {
            settle(&emit, ""); // 没有音频=没听清(NoSpeech), 不进整段推理
            return;
        }
        if released_while_waiting && (pending.len() as f64 / 16000.0) <= run_whole_limit_secs(&session) {
            run_whole(&mut session, &pending, &run_opts, &emit, "排队期已松手整段");
            return;
        }

        // 真流式会话: encoder 块缓存 + decoder KV 跨拍复用(见文件头)。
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

        let backlog_secs = pending.len() as f32 / 16000.0;
        let mut fed_secs: f32 = 0.0;
        let t0 = std::time::Instant::now();
        crate::log::elog(&format!(
            "[native] 流式会话开始 tick={}ms 等租约攒下={:.1}s{}",
            tick.as_millis(),
            backlog_secs,
            if released_while_waiting { " (等待期间已松手)" } else { "" }
        ));
        // 手里有攒下的音频(或已松手)就不空等第一个节拍, 立刻喂
        let mut kick = released_while_waiting || !pending.is_empty();

        loop {
            // 等待期间已松手(且音频超长退回流式): 第一拍即收尾
            let mut finishing = released_while_waiting;
            // 等到下一节拍(期间逐条收音频 / Finish / Abort)
            let deadline = tokio::time::Instant::now() + if kick { Duration::ZERO } else { tick };
            kick = false;
            while !finishing {
                let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remain.is_zero() {
                    break;
                }
                match tokio::time::timeout(remain, rx.recv()).await {
                    Ok(Some(Cmd::Feed(bytes))) => pending.extend(i16le_to_f32(&bytes)),
                    Ok(Some(Cmd::Finish)) => finishing = true,
                    Ok(Some(Cmd::Abort)) | Ok(None) => {
                        abandon(&guard.token, stream, "Abort");
                        return; // 不结算(契约: Abort 丢弃)
                    }
                    Err(_) => break, // 节拍到
                }
            }
            // 节拍到达(或已见 Finish): 把此刻已排队的命令一次性抽干——积压的音频
            // 合并成一拍喂入, 引擎按 ≤半窗的大步消化(不再是 0.3s 一刀切到底)
            match drain_queued(&mut rx, &mut pending) {
                Drain::Open => {}
                Drain::Finish => finishing = true,
                Drain::Aborted => {
                    abandon(&guard.token, stream, "Abort");
                    return;
                }
            }
            // 空窗(还没声音数据)直接等下一拍, 不空推
            if pending.is_empty() && !finishing {
                continue;
            }
            let seg_secs = pending.len() as f32 / 16000.0;
            let t1 = std::time::Instant::now();
            // finishing 拍先喂尾巴再收尾: Feed 常与 Finish 同拍到达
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
                // Esc 的外部打断(abort_in_flight): 在飞计算返回 ABORTED=会话已取消
                Err(e) if is_aborted(&e) => {
                    abandon(&guard.token, stream, "外部打断");
                    return;
                }
                Err(e) => {
                    // 其余一切失败=结算 Error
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
    use super::*;

    #[test]
    fn i16le_conversion_range() {
        assert_eq!(i16le_to_f32(&[0, 0]), vec![0.0]);
        assert_eq!(i16le_to_f32(&[0, 128]), vec![-1.0]); // i16::MIN
        assert!((i16le_to_f32(&[255, 127])[0] - 32767.0 / 32768.0).abs() < 1e-9);
        // 奇数字节尾部丢弃(chunks_exact 语义, 防错位): [1,2] → 1+2*256=513
        assert_eq!(i16le_to_f32(&[1, 2, 3]), vec![513.0 / 32768.0]);
    }

    /// 节拍到达时把已排队的命令一次性抽干: 音频全部合并进本拍, Finish 之后的(按序
    /// 不该有的)命令不再收。
    #[test]
    fn drain_queued_merges_backlog_and_stops_at_finish() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();
        let mut pending = Vec::new();
        assert_eq!(drain_queued(&mut rx, &mut pending), Drain::Open, "空通道");
        for bytes in [vec![1, 0], vec![2, 0], vec![3, 0]] {
            tx.send(Cmd::Feed(bytes)).unwrap();
        }
        tx.send(Cmd::Finish).unwrap();
        tx.send(Cmd::Feed(vec![9, 0])).unwrap(); // Finish 之后不该再有音频; 有也不收
        assert_eq!(drain_queued(&mut rx, &mut pending), Drain::Finish);
        assert_eq!(pending, vec![1.0 / 32768.0, 2.0 / 32768.0, 3.0 / 32768.0], "三拍积压合并成一份");
        assert_eq!(pending.len(), 3, "抽到 Finish 即停: 其后的音频不进 pending(调用方据此收尾, 不再收)");
    }

    #[test]
    fn drain_queued_reports_abort() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();
        tx.send(Cmd::Feed(vec![1, 0])).unwrap();
        tx.send(Cmd::Abort).unwrap();
        let mut pending = Vec::new();
        assert_eq!(drain_queued(&mut rx, &mut pending), Drain::Aborted);
        assert_eq!(pending.len(), 1);
    }
}

/// 等流租约期间的收音频逻辑(不需要模型: 租约来源与通道内容都是构造的)。
#[cfg(test)]
mod lease_tests {
    use super::*;
    use std::sync::Arc as StdArc;
    use std::time::{Duration, Instant};

    /// 起一个"占着流租约的上一条会话": 拿到锁后回执, 收到放行信号才归还。
    /// 返回放行信号端(drop 即放行)。
    async fn hold_lease(lease: StdArc<tokio::sync::Mutex<()>>) -> tokio::sync::oneshot::Sender<()> {
        let (got_tx, got_rx) = tokio::sync::oneshot::channel();
        let (rel_tx, rel_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let g = lease.lock().await;
            let _ = got_tx.send(());
            let _ = rel_rx.await;
            drop(g);
        });
        let _ = got_rx.await;
        rel_tx
    }

    /// 2026-12-13 真机(model busy)的回归金标: 上一条还占着流时, 本条的录音照常
    /// 攒进 pending; 等待期间松手被如实记下; 租约没到手绝不提前返回; 到手后音频一片不少。
    #[test]
    fn waiting_for_lease_collects_audio_and_notes_release() {
        use std::sync::atomic::Ordering;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let lease = StdArc::new(tokio::sync::Mutex::new(()));
            let release = hold_lease(lease.clone()).await; // 上一条会话占着流
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();
            let fed_done = StdArc::new(std::sync::atomic::AtomicBool::new(false));
            // 发送端留在任务返回值里不 drop: 通道提前关闭(无 Finish)会被当成取消
            let feeder = {
                let fed_done = fed_done.clone();
                tokio::spawn(async move {
                    // 本条的录音: 分片陆续到达, 然后用户松手
                    for _ in 0..5 {
                        tokio::time::sleep(Duration::from_millis(4)).await;
                        tx.send(Cmd::Feed(vec![1, 0, 2, 0])).unwrap();
                    }
                    tx.send(Cmd::Finish).unwrap();
                    fed_done.store(true, Ordering::SeqCst);
                    tx
                })
            };
            let mut pending = Vec::new();
            let mut released = false;
            // Box::pin: 拿到租约后显式 drop 这个 future, 对 pending/released 的借用随之结束
            let mut waiting = Box::pin(wait_lease_draining(&lease, &mut rx, &mut pending, &mut released));
            // 反复短轮询(每次顺带收走通道里已到的命令), 直到录音分片全部到齐再多轮询一阵:
            // 租约被占, 所以 future 始终 Pending
            let mut early = None;
            let mut settled_rounds = 0;
            for _ in 0..400 {
                if let Ok(v) = tokio::time::timeout(Duration::from_millis(2), waiting.as_mut()).await {
                    early = Some(v);
                    break;
                }
                if fed_done.load(Ordering::SeqCst) {
                    settled_rounds += 1;
                    if settled_rounds >= 25 {
                        break;
                    }
                }
            }
            assert!(fed_done.load(Ordering::SeqCst), "录音分片应已全部到齐");
            assert!(early.is_none(), "上一条还占着流租约: 必须继续等, 不能抢开第二条流");
            let t0 = Instant::now();
            let _ = release.send(()); // 上一条归还流租约
            let guard = tokio::time::timeout(Duration::from_secs(2), waiting.as_mut())
                .await
                .expect("上一条归还后应拿到租约")
                .expect("不是被取消");
            assert!(t0.elapsed() < Duration::from_secs(1));
            drop(guard);
            drop(waiting);
            assert_eq!(pending.len(), 10, "等待期间 5 片 × 2 样本全部攒下");
            assert_eq!(&pending[..4], &[1.0 / 32768.0, 2.0 / 32768.0, 1.0 / 32768.0, 2.0 / 32768.0]);
            assert!(released, "等待期间的松手被记下");
            assert!(lease.try_lock().is_ok(), "guard 释放后租约可再被下一条取得");
            let _tx = feeder.await.unwrap(); // 取回发送端(测试结束才关闭通道)
        });
    }

    /// 等租约期间被取消(Esc): 立即以 Err 返回, 不结算; 已收的音频随之丢弃。
    #[test]
    fn abort_while_waiting_returns_promptly() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let lease = StdArc::new(tokio::sync::Mutex::new(()));
            let _keep = hold_lease(lease.clone()).await; // 一直占着
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();
            tx.send(Cmd::Feed(vec![1, 0])).unwrap();
            tx.send(Cmd::Abort).unwrap();
            let (mut pending, mut released) = (Vec::new(), false);
            let t0 = Instant::now();
            let r = tokio::time::timeout(Duration::from_secs(2), wait_lease_draining(&lease, &mut rx, &mut pending, &mut released))
                .await
                .expect("不应卡在等待上");
            assert!(r.is_err(), "Abort → Err(())");
            assert!(t0.elapsed() < Duration::from_secs(1));
            assert_eq!(pending.len(), 1);
        });
    }

    /// 等租约期间通道关闭(发送端全丢, 没有 Finish): 同样按取消处理, 不结算。
    #[test]
    fn closed_channel_while_waiting_is_an_abort() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let lease = StdArc::new(tokio::sync::Mutex::new(()));
            let _keep = hold_lease(lease.clone()).await;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();
            drop(tx);
            let (mut pending, mut released) = (Vec::new(), false);
            let r = tokio::time::timeout(Duration::from_secs(2), wait_lease_draining(&lease, &mut rx, &mut pending, &mut released))
                .await
                .expect("不应卡在等待上");
            assert!(r.is_err());
        });
    }
}

/// 需要本地模型的引擎级验证。默认忽略(CI/无模型机器不假绿也不红):
/// `DENPA_JACK_TEST_MODEL=<gguf 路径> cargo test --lib -- --ignored --nocapture`
#[cfg(test)]
mod engine_tests {
    use super::*;
    use std::sync::Arc as StdArc;
    use std::time::{Duration, Instant};

    /// 这些用例共用 live 模型槽与流租约, 必须串行
    static ENGINE_TESTS: Mutex<()> = Mutex::new(());

    fn engine_guard() -> std::sync::MutexGuard<'static, ()> {
        ENGINE_TESTS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 用例收尾: 卸载两个模型槽。把模型留到进程退出会在静态析构阶段释放 ggml-metal
    /// 设备, 命中 rsets 断言直接 SIGABRT(vendored 库既有的退出崩溃, App 正常退出同样
    /// 命中——与本轮改动无关); 进程存活时提前释放则干净退出。调用前须已 drop 全部
    /// Model/Session 克隆。
    fn unload_models() {
        *slot().lock().unwrap() = None;
        *rerun_slot().lock().unwrap() = None;
    }

    fn model_file() -> std::path::PathBuf {
        let p = std::path::PathBuf::from(std::env::var("DENPA_JACK_TEST_MODEL").expect("需要 DENPA_JACK_TEST_MODEL=<gguf 路径>"));
        assert!(p.exists(), "模型文件不存在: {}", p.display());
        p
    }

    /// 16k mono s16 WAV → f32(走 RIFF 块表找 data, 不假定 44 字节头)
    fn wav_pcm16(path: &std::path::Path) -> Vec<f32> {
        let raw = std::fs::read(path).unwrap_or_else(|e| panic!("读 {} 失败: {e}", path.display()));
        assert_eq!(&raw[0..4], b"RIFF", "RIFF 头");
        let mut pos = 12usize;
        while pos + 8 <= raw.len() {
            let id = &raw[pos..pos + 4];
            let len = u32::from_le_bytes([raw[pos + 4], raw[pos + 5], raw[pos + 6], raw[pos + 7]]) as usize;
            if id == b"data" {
                return i16le_to_f32(&raw[pos + 8..(pos + 8 + len).min(raw.len())]);
            }
            pos += 8 + len + (len & 1);
        }
        panic!("wav 没有 data 块");
    }

    /// 夹具(12.2s 中文 TTS)首尾相接 repeat 遍
    fn tiled(repeat: usize) -> Vec<f32> {
        let one = wav_pcm16(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/sample_long_16k.wav"));
        let mut v = Vec::with_capacity(one.len() * repeat);
        for _ in 0..repeat {
            v.extend_from_slice(&one);
        }
        v
    }

    /// f32 → i16le 字节(录音链路的 Feed 载荷格式), 每 200ms(6400B)一片
    fn feed_bytes(pcm: &[f32]) -> Vec<Vec<u8>> {
        let mut bytes = Vec::with_capacity(pcm.len() * 2);
        for &s in pcm {
            let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes.chunks(6400).map(|c| c.to_vec()).collect()
    }

    type Events = StdArc<Mutex<Vec<AsrEvent>>>;

    /// 与 App 同构: 每条会话一个专用 current_thread runtime 线程跑 Native.run
    fn start(path: &std::path::Path, gen: u64) -> (std::thread::JoinHandle<()>, tokio::sync::mpsc::UnboundedSender<Cmd>, Events) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();
        let events: Events = StdArc::new(Mutex::new(Vec::new()));
        let ev = events.clone();
        let ctx = EngineCtx {
            api_key: String::new(),
            base_url: String::new(),
            hotwords: vec![],
            model_path: path.display().to_string(),
            partial_tick_secs: 0.3,
            language: None,
            rerun: false,
            gen,
        };
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                Native.run(ctx, rx, move |e| ev.lock().unwrap().push(e)).await;
            });
        });
        (handle, tx, events)
    }

    /// 让会话先出字(=它已拿到流租约、正在流式识别): 每 300ms 补一片音频, 直到出现
    /// 第一拍 partial。`from` 推进到已送出的片数(调用方从这里接着喂)。
    fn feed_until_first_partial(
        tx: &tokio::sync::mpsc::UnboundedSender<Cmd>,
        ev: &Events,
        chunks: &[Vec<u8>],
        from: &mut usize,
        timeout: Duration,
    ) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < timeout {
            if ev.lock().unwrap().iter().any(|e| matches!(e, AsrEvent::Partial(_))) {
                return true;
            }
            if *from < chunks.len() {
                let _ = tx.send(Cmd::Feed(chunks[*from].clone()));
                *from += 1;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        false
    }

    /// 恰好一次结算、没有失败、结果非空; 返回结果文本
    fn assert_settled(name: &str, ev: &Events) -> String {
        let ev = ev.lock().unwrap();
        let errors: Vec<String> = ev
            .iter()
            .filter_map(|e| if let AsrEvent::Error(m) = e { Some(m.clone()) } else { None })
            .collect();
        assert!(errors.is_empty(), "{name} 不应失败: {errors:?}");
        let results: Vec<String> = ev
            .iter()
            .filter_map(|e| if let AsrEvent::Result(t) = e { Some(t.clone()) } else { None })
            .collect();
        assert_eq!(results.len(), 1, "{name} 恰好结算一次");
        assert!(!results[0].trim().is_empty(), "{name} 结果非空");
        results.into_iter().next().unwrap()
    }

    fn partials(ev: &Events) -> usize {
        ev.lock().unwrap().iter().filter(|e| matches!(e, AsrEvent::Partial(_))).count()
    }

    fn stream_opts() -> transcribe_cpp::StreamOptions {
        transcribe_cpp::StreamOptions {
            family: Some(transcribe_cpp::StreamExtension::Qwen3AsrStream(
                transcribe_cpp::Qwen3AsrStreamOptions { chunk_ms: Some(300) },
            )),
            ..Default::default()
        }
    }

    fn strip_punct(s: &str) -> Vec<char> {
        s.chars().filter(|c| c.is_alphanumeric()).collect()
    }

    /// 逐字相似度 = 2·LCS / (|a|+|b|)
    fn char_similarity(a: &[char], b: &[char]) -> f64 {
        let mut prev = vec![0usize; b.len() + 1];
        let mut cur = vec![0usize; b.len() + 1];
        for i in 1..=a.len() {
            for j in 1..=b.len() {
                cur[j] = if a[i - 1] == b[j - 1] { prev[j - 1] + 1 } else { prev[j].max(cur[j - 1]) };
            }
            std::mem::swap(&mut prev, &mut cur);
            cur.iter_mut().for_each(|x| *x = 0);
        }
        2.0 * prev[b.len()] as f64 / (a.len() + b.len()) as f64
    }

    fn space_count(s: &str) -> usize {
        s.chars().filter(|c| *c == ' ').count()
    }

    /// 大块积压(松手时全部音频一次喂入, 单次 feed 40s 级): 引擎按 ≤半窗的大步消化,
    /// 每次-feed 后不留 0.3s 碎片往后拖; 字数与整段推理一致; 不溢出解码上下文
    /// (vendored 守卫会把溢出报成 INPUT_TOO_LONG 而不是越界写, 所以 Ok 即未溢出);
    /// 中文跨 30s 窗拼接不多出空格。
    #[test]
    #[ignore = "需要本地 GGUF 模型: DENPA_JACK_TEST_MODEL=<路径>"]
    fn stream_big_backlog_matches_whole_run_without_kv_overflow_or_join_space() {
        let _g = engine_guard();
        let path = model_file();
        let model = acquire(&path).expect("加载模型");
        let pcm = tiled(8); // 12.2s × 8 ≈ 97.8s: 跨 3 个以上的 30s 窗
        let secs = pcm.len() as f64 / 16000.0;

        // 参照稿: 单遍夹具整段推理一次, 首尾相接 8 遍就是这份音频的真实内容。
        // (不拿"整段 run 一次"当参照: 8 遍完全相同的话在一次生成里会被模型自身的重复
        // 抑制吞掉约两遍——首轮实测整段 342 字 vs 流式 456 字(=57×8); 真实语音没有这个
        // 问题, 156.9s 真人录音整段 run 完整。整段 run 的结果仍打印出来供对照。)
        let mut ref_session = model.session().unwrap();
        let limits = ref_session.limits().unwrap();
        eprintln!(
            "[test] 引擎自报上限: n_ctx={} max_audio_ms={} max_kv_bytes={}; run 整段上限取 {}s",
            limits.effective_n_ctx,
            limits.effective_max_audio_ms,
            limits.max_kv_bytes,
            run_whole_limit_secs(&ref_session)
        );
        let one_text = ref_session
            .run(&tiled(1), &transcribe_cpp::RunOptions::default())
            .expect("单遍夹具整段推理")
            .text
            .trim()
            .to_string();
        assert!(one_text.chars().count() >= 20, "单遍夹具参照稿应有实质内容: {one_text}");
        let t0 = Instant::now();
        let whole = ref_session
            .run(&pcm, &transcribe_cpp::RunOptions::default())
            .expect("整段推理")
            .text
            .trim()
            .to_string();
        eprintln!("[test] 对照(整段 run 一次, 8 遍相同的话): {secs:.1}s 音频 耗时 {}ms 字数 {}\n[test]   整段 run 全文: {whole}", t0.elapsed().as_millis(), whole.chars().count());

        // 流式: 三次巨型 feed(≈40s / 40s / 余量), 模拟松手时积压一次喂入
        let mut session = model.session().unwrap();
        let mut stream = session.stream(&transcribe_cpp::RunOptions::default(), &stream_opts()).unwrap();
        let mut pos = 0usize;
        let mut feed_total = 0u128;
        for want in [40.0f64, 40.0, secs] {
            let n = ((want * 16000.0) as usize).min(pcm.len() - pos);
            let t = Instant::now();
            let u = stream.feed(&pcm[pos..pos + n]).expect("喂入积压(溢出解码上下文会在这里报错)");
            // 积压全部消化: 通道侧最多剩不足一片(300ms)的零头, 留给 finalize 收
            assert!(u.buffered_ms < 300, "一次 feed 应把积压全部消化, 不留碎片往后拖(剩 {}ms)", u.buffered_ms);
            if pos + n < pcm.len() {
                assert_eq!(u.buffered_ms, 0, "非末次 feed 的积压(整秒数)应被整步消化完");
            }
            let dt = t.elapsed().as_millis();
            feed_total += dt as u128;
            eprintln!("[test] 一次喂入 {:.1}s 积压: 耗时 {dt}ms", n as f64 / 16000.0);
            pos += n;
            if pos >= pcm.len() {
                break;
            }
        }
        let t = Instant::now();
        stream.finalize().expect("finalize(溢出解码上下文会在这里报错)");
        eprintln!("[test] finalize 耗时 {}ms; 流式合计 {}ms", t.elapsed().as_millis(), feed_total + t.elapsed().as_millis() as u128);
        let text = stream.text().full.trim().to_string();

        // 真实内容 = 单遍稿 × 8
        let expected = one_text.repeat(8);
        let (a, b) = (expected.chars().count(), text.chars().count());
        let sim = char_similarity(&strip_punct(&expected), &strip_punct(&text));
        let head: String = strip_punct(&one_text).into_iter().take(8).collect();
        let spoken = text.matches(&head).count();
        eprintln!(
            "[test] 流式最终稿 {b} 字 / 参照(单遍 {} 字 × 8 = {a} 字) / 逐字相似度 {sim:.3}; 这句话在流式稿里出现 {spoken} 遍; 空格数 流式={} 整段run={}\n[test]   流式全文: {text}",
            one_text.chars().count(),
            space_count(&text),
            space_count(&whole)
        );
        assert_eq!(spoken, 8, "8 遍话应逐遍都在: 流式稿里这句话出现 {spoken} 遍");
        assert!(
            (a as i64 - b as i64).abs() * 20 <= a as i64,
            "流式字数 {b} 与参照 {a} 相差超过 5%: 流式稿尾部=…{}",
            text.chars().rev().take(24).collect::<String>().chars().rev().collect::<String>()
        );
        assert!(sim >= 0.95, "与参照逐字相似度 {sim:.3} 偏低(内容缺失、重复或串位)");
        assert!(
            space_count(&text) <= space_count(&one_text) * 8,
            "中文跨窗拼接多出了空格(流式 {} 个 > 单遍稿的 8 倍 {} 个)",
            space_count(&text),
            space_count(&one_text) * 8
        );
        drop(stream);
        drop(session);
        drop(ref_session);
        drop(model);
        unload_models();
    }

    /// 实录长音频回归(可选): DENPA_JACK_TEST_WAV=<16k mono wav, 60s 以上>。
    /// 整段音频按 40s 一口喂进流式(=松手时积压一次到达), 最终稿与整段一次推理逐字比对,
    /// 并打印两条路径的耗时。真实语音没有"相同内容重复"的问题, 整段 run 是可靠参照。
    #[test]
    #[ignore = "需要本地模型与一段实录 wav: DENPA_JACK_TEST_MODEL + DENPA_JACK_TEST_WAV"]
    fn real_recording_big_backlog_matches_whole_run() {
        let Some(wav) = std::env::var("DENPA_JACK_TEST_WAV").ok().filter(|s| !s.trim().is_empty()) else {
            eprintln!("[test] SKIP: 未设置 DENPA_JACK_TEST_WAV(实录 wav), 本用例未执行");
            return;
        };
        let _g = engine_guard();
        let path = model_file();
        let model = acquire(&path).expect("加载模型");
        let pcm = wav_pcm16(std::path::Path::new(&wav));
        let secs = pcm.len() as f64 / 16000.0;
        assert!(secs > 60.0, "本用例要 60s 以上的长录音, 实际 {secs:.1}s");

        let mut ref_session = model.session().unwrap();
        let t0 = Instant::now();
        let whole = ref_session
            .run(&pcm, &transcribe_cpp::RunOptions::default())
            .expect("整段推理")
            .text
            .trim()
            .to_string();
        let run_ms = t0.elapsed().as_millis();
        drop(ref_session);

        let mut session = model.session().unwrap();
        let mut stream = session.stream(&transcribe_cpp::RunOptions::default(), &stream_opts()).unwrap();
        let mut pos = 0usize;
        let mut feeds = 0usize;
        let t1 = Instant::now();
        while pos < pcm.len() {
            let n = (40 * 16000).min(pcm.len() - pos);
            stream.feed(&pcm[pos..pos + n]).expect("喂入积压");
            pos += n;
            feeds += 1;
        }
        stream.finalize().expect("finalize");
        let stream_ms = t1.elapsed().as_millis();
        let text = stream.text().full.trim().to_string();

        let (a, b) = (whole.chars().count(), text.chars().count());
        let sim = char_similarity(&strip_punct(&whole), &strip_punct(&text));
        eprintln!(
            "[test] 实录 {secs:.1}s: 整段 run {run_ms}ms/{a} 字; 流式 {feeds} 口喂入共 {stream_ms}ms/{b} 字; 逐字相似度 {sim:.3}; 空格数 流式={} 整段={}",
            space_count(&text),
            space_count(&whole)
        );
        assert!(a >= 300, "整段稿应有实质内容: {a} 字");
        assert!(
            (a as i64 - b as i64).abs() * 20 <= a as i64,
            "流式字数 {b} 与整段 {a} 相差超过 5%: 流式稿尾部=…{}",
            text.chars().rev().take(24).collect::<String>().chars().rev().collect::<String>()
        );
        assert!(sim >= 0.90, "与整段推理逐字相似度 {sim:.3} 偏低(内容缺失、重复或串位)");
        assert!(space_count(&text) <= space_count(&whole), "中文跨窗拼接多出了空格");
        drop(stream);
        drop(session);
        drop(model);
        unload_models();
    }

    /// 两段连按(A 持流未放时 B 开始录音与松手): B 不报 model busy, 两段都恰好结算一次。
    /// 场景一: B 在等租约期间就松手; 场景二: B 拿到租约时还在录。
    #[test]
    #[ignore = "需要本地 GGUF 模型: DENPA_JACK_TEST_MODEL=<路径>"]
    fn second_press_queues_for_stream_lease_and_both_settle() {
        let _g = engine_guard();
        let path = model_file();
        let _ = acquire(&path).expect("预热模型");
        let a_chunks = feed_bytes(&tiled(2)); // 24.4s

        // ── 场景一: A 持流在途, B 按下后立刻松手(全部音频+Finish 一次性入队) ──
        let (a_handle, a_tx, a_ev) = start(&path, 1);
        let mut next = 0usize;
        assert!(
            feed_until_first_partial(&a_tx, &a_ev, &a_chunks, &mut next, Duration::from_secs(120)),
            "A 应先拿到流租约并开始出字"
        );
        let t_b = Instant::now();
        let (b_handle, b_tx, b_ev) = start(&path, 2);
        for chunk in feed_bytes(&tiled(2)) {
            b_tx.send(Cmd::Feed(chunk)).unwrap();
        }
        b_tx.send(Cmd::Finish).unwrap();
        // A 继续按节奏把剩下的说完, 然后松手
        while next < a_chunks.len() {
            a_tx.send(Cmd::Feed(a_chunks[next].clone())).unwrap();
            next += 1;
            if next % 3 == 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        a_tx.send(Cmd::Finish).unwrap();
        let ta = Instant::now();
        a_handle.join().unwrap();
        b_handle.join().unwrap();
        eprintln!(
            "[test] 场景一(等租约期间已松手): A {}ms 结算, B 自按下到结算 {}ms, B 流式 partial {} 拍",
            ta.elapsed().as_millis(),
            t_b.elapsed().as_millis(),
            partials(&b_ev)
        );
        let a_text = assert_settled("A(场景一)", &a_ev);
        let b_text = assert_settled("B(场景一)", &b_ev);
        assert!(
            a_text.chars().count() > 100 && b_text.chars().count() > 100,
            "两段都是完整的长句: A {} 字 / B {} 字",
            a_text.chars().count(),
            b_text.chars().count()
        );
        assert_eq!(partials(&b_ev), 0, "B 等租约期间已松手: 走整段一次推理, 不产生流式 partial");

        // ── 场景二: A 很快说完, B 拿到租约时还在录 ──
        let (a2_handle, a2_tx, a2_ev) = start(&path, 3);
        let a2_chunks = feed_bytes(&tiled(1)); // 12.2s
        let mut a2_next = 0usize;
        assert!(
            feed_until_first_partial(&a2_tx, &a2_ev, &a2_chunks, &mut a2_next, Duration::from_secs(60)),
            "A2 应拿到流租约"
        );
        let (b2_handle, b2_tx, b2_ev) = start(&path, 4);
        while a2_next < a2_chunks.len() {
            a2_tx.send(Cmd::Feed(a2_chunks[a2_next].clone())).unwrap();
            a2_next += 1;
        }
        a2_tx.send(Cmd::Finish).unwrap();
        // B2 按住慢慢说: 每 100ms 送 200ms 音频, 持续约 6s(A2 在此期间算完并归还租约)
        let b2_chunks = feed_bytes(&tiled(1));
        for chunk in &b2_chunks {
            let _ = b2_tx.send(Cmd::Feed(chunk.clone()));
            std::thread::sleep(Duration::from_millis(100));
        }
        b2_tx.send(Cmd::Finish).unwrap();
        a2_handle.join().unwrap();
        b2_handle.join().unwrap();
        eprintln!("[test] 场景二(拿到租约时仍在录): B2 流式 partial {} 拍", partials(&b2_ev));
        assert_settled("A(场景二)", &a2_ev);
        assert_settled("B(场景二)", &b2_ev);
        unload_models();
    }

    /// Esc 打断在飞计算: A 正在算一大块积压时 abort_in_flight(别的 gen) 不影响它;
    /// abort_in_flight(A 的 gen) 让它远早于算完就返回, 且不结算(Abort 丢弃)。
    #[test]
    #[ignore = "需要本地 GGUF 模型: DENPA_JACK_TEST_MODEL=<路径>"]
    fn abort_in_flight_interrupts_only_the_target_session() {
        let _g = engine_guard();
        let path = model_file();
        let _ = acquire(&path).expect("预热模型");
        let (a_handle, a_tx, a_ev) = start(&path, 11);
        let lead = feed_bytes(&tiled(1));
        let mut lead_next = 0usize;
        assert!(
            feed_until_first_partial(&a_tx, &a_ev, &lead, &mut lead_next, Duration::from_secs(60)),
            "A 应拿到流租约并出字"
        );
        // 一次喂入 ~196s 积压: 这一次 feed 要连续算十几步(远超一秒)
        for _ in 0..2 {
            for chunk in feed_bytes(&tiled(8)) {
                a_tx.send(Cmd::Feed(chunk)).unwrap();
            }
        }
        std::thread::sleep(Duration::from_millis(500)); // 让它进入这一次 feed 的计算
        abort_in_flight(99); // 不相关的会话代: 不命中
        std::thread::sleep(Duration::from_millis(500));
        assert!(!a_handle.is_finished(), "别的 gen 的打断不应影响 A");
        let t0 = Instant::now();
        abort_in_flight(11);
        a_handle.join().unwrap();
        let dt = t0.elapsed();
        eprintln!("[test] 打断在飞计算后 {}ms 返回", dt.as_millis());
        assert!(dt < Duration::from_secs(5), "打断应远快于把 196s 积压算完, 实际 {}ms", dt.as_millis());
        let ev = a_ev.lock().unwrap();
        assert!(
            ev.iter().all(|e| matches!(e, AsrEvent::Partial(_))),
            "中止不结算(没有 Result/NoSpeech/Error): {ev:?}"
        );
        drop(ev);
        unload_models();
    }
}

