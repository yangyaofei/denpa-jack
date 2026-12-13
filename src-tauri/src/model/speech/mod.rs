// 引擎域: 契约(contract.rs) + 四引擎(doubao/zhipu/local/native) + 会话调度(本文件)。
// 引擎事件 → 前端事件; 交接箱与会话同生命周期: ctrl_start 建, stop 写入, 引擎 Result take——无全局会话状态
// (D9: OpenAI Realtime 引擎已移除——从未实测且收尾固定等满 30s; 协议子集由本地网关 local.rs 使用)
// (2026-11-22: 内置引擎从 Python 网关切到 native=transcribe.cpp 进程内, local/gateway 保留为外部网关后门)
mod contract;
mod doubao;
/// 会话驱动 plumbing: WS 引擎共用的双输入单通道骨架(C37 提炼, 见文件头)
pub(crate) mod driver;
/// 内置网关子进程生命周期管理(denpa-asr): 随机端口登记/探活收尸/两段式停止/日志尾部。
/// 与 local.rs(WS 客户端引擎)配对——客户端连的就是这个网关。
/// 内置引擎已切 native(进程内); 本模块仅供显式 local 档案(外部网关)使用。
pub mod gateway;
mod local;
/// 内置引擎(native): transcribe.cpp 进程内推理+外层循环伪流式, 见文件头选型依据
pub mod native;
mod zhipu;

pub use contract::{AsrEvent, Cmd};
use std::sync::{Arc, Mutex};

/// 引擎会话上下文: spawn_session 解析好的输入, 引擎各自取所需
/// (zhipu 无热词支持, local 无鉴权走 base_url——不用的字段以 _ 标注)
pub struct EngineCtx {
    pub api_key: String,
    pub base_url: String,
    pub hotwords: Vec<String>,
    /// 内置引擎(native): GGUF 绝对路径(其余引擎忽略)
    pub model_path: String,
    /// 内置引擎(native): 外层循环节拍秒(其余引擎忽略)
    pub partial_tick_secs: f64,
    /// 内置引擎(native): 语言提示(None=自动检测, E6 实测中文全对且静音免疫)
    pub language: Option<String>,
    /// 内置引擎(native): true=重转槽(独立 Model 实例, E5: 后台重转与前台
    /// 录音隔离, 交替零惩罚; 真并发 GPU 互拖 1.6-2.3× 可接受)
    pub rerun: bool,
    /// 会话代(live 录音的段号; 重转/失败段重试为 0)。内置引擎用它登记在飞会话,
    /// Esc 中止按它精确打断正在算的那一条
    pub gen: u64,
}

/// 引擎统一接口(阶段A 接口收敛): 每个引擎一个会话运行器,
/// 生命线 = 连接 → Feed* → Finish → 恰好一次结算(Result | NoSpeech | Error)。
/// 骨架差异(watchdog vs select vs 同步累积)是各引擎实测调过的行为, 阶段B 再统一。
/// 命令通道无界: 录音侧发送永不阻塞(录音不因引擎落后而卡)、永不丢帧——
/// 音频顺序即采集顺序, 松手线程在录音桥排空后发的 Finish 严格排在全部音频之后。
#[allow(async_fn_in_trait)] // 仅 crate 内静态分派, 不需要 Send 自动 trait
pub trait AsrEngine<E: Fn(AsrEvent) + Send + 'static> {
    async fn run(self, ctx: EngineCtx, rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>, emit: E);
}

/// 对当前引擎发取消: 经 AppState 的会话镜像(Esc 中止转写中的会话)。
/// 机制通道(send_current)不对外——外部只表达意图"取消当前"。
pub fn cancel_current(app: &tauri::AppHandle) {
    send_current(app, Cmd::Abort)
}

/// 打断一条在途识别正在算的那一步(Esc 取消录音中的会话)。Abort 命令走该会话
/// 自己的通道(调用方持有), 引擎循环回到接收处即丢弃会话; 这一步负责让阻塞在
/// 计算里的循环立刻返回——按会话代精确命中, 排队等流租约的会话不受影响。
pub fn interrupt_recognition(gen: u64) {
    native::abort_in_flight(gen);
}

/// 对当前引擎发命令(域内+测试通道用; 外部用意图包装如 cancel_current)
pub fn send_current(app: &tauri::AppHandle, cmd: Cmd) {
    use tauri::Manager;
    if let Some(tx) = app
        .state::<std::sync::Mutex<crate::AppState>>()
        .lock()
        .unwrap()
        .engine_mirror
        .as_ref()
    {
        let _ = tx.send(cmd);
    }
}

pub type HandoffBox = Arc<Mutex<Option<crate::pipeline::SessionHandoff>>>;

/// 引擎收尾等待窗口(松开后等服务端最终结果的兜底上限)——全引擎统一
pub const FINALIZE_TIMEOUT_SECS: u64 = 30;

/// 豆包收尾等待窗口: Finish 后此秒数内无最终帧则用已收文本结算
pub const DOUBAO_FINALIZE_TIMEOUT_SECS: u64 = 3;

/// 结算契约(恰好一次): 空文本=没听清(NoSpeech, 不是失败), 非空=Result。
/// local 收尾调用此处; doubao 因需记录文本长度日志保留本地实现(见 doubao::settle)。
pub fn settle(emit: &impl Fn(AsrEvent), text: &str) {
    if text.trim().is_empty() {
        emit(AsrEvent::NoSpeech("没听清(转写为空)".into()));
    } else {
        emit(AsrEvent::Result(text.to_string()));
    }
}

/// ASR 档案解析: 从配置选出本会话引擎与 key——从 recording.rs 归位(阶段A 第2步),
/// "哪个引擎可用什么参数跑"是引擎域的事(engine→config/gateway 单向依赖)。
pub fn resolve_engine(cfg: &crate::config::Config) -> Result<(crate::config::AsrProfile, String), String> {
    // 内置本地引擎: type/name 定死的特化 provider(2026-10-08 用户定则)——
    // 不占档案列表、零配置。2026-11-22 起实现切 native(transcribe.cpp 进程内),
    // 模型路径/节拍在 transcribe() 侧解析(需要 AppHandle 取 data_dir)
    if cfg.active_asr_id == crate::model::speech::gateway::BUILTIN_ID {
        let p = crate::config::AsrProfile {
            id: crate::model::speech::gateway::BUILTIN_ID.into(),
            name: "内置本地引擎".into(),
            provider: "native".into(),
            api_key: String::new(),
            base_url: String::new(),
        };
        return Ok((p, String::new()));
    }
    let profile = cfg
        .asr_profiles
        .iter()
        .find(|p| p.id == cfg.active_asr_id)
        .cloned()
        .or_else(|| cfg.asr_profiles.first().cloned())
        .ok_or("没有 ASR 档案, 请先在设置中添加")?;
    if !["volcengine", "zhipu", "local"].contains(&profile.provider.as_str()) {
        return Err(format!("未知引擎: {}", profile.provider));
    }
    // 本地/内置网关无鉴权：不需要 Key(空 Key 池也能用)
    if profile.provider == "local" {
        return Ok((profile, String::new()));
    }
    let key = if profile.api_key.is_empty() {
        cfg.keys.first().cloned().ok_or("没有 API Key")?
    } else {
        profile.api_key.clone()
    };
    Ok((profile, key))
}

#[cfg(test)]
mod tests {
    use super::resolve_engine;

    #[test]
    fn resolve_asr_rejects_unknown_provider() {
        let mut cfg = crate::config::default_config();
        cfg.active_asr_id = "x".into();
        cfg.asr_profiles = vec![crate::config::AsrProfile {
            id: "x".into(), name: "x".into(), provider: "bogus".into(), api_key: "k".into(), base_url: String::new(),
        }];
        assert!(resolve_engine(&cfg).is_err());
    }
    #[test]
    fn resolve_asr_falls_back_to_first_profile() {
        let mut cfg = crate::config::default_config();
        cfg.active_asr_id = "nope".into();
        cfg.asr_profiles = vec![crate::config::AsrProfile {
            id: "p1".into(), name: "豆包".into(), provider: "volcengine".into(), api_key: "k1".into(), base_url: String::new(),
        }];
        let (p, k) = resolve_engine(&cfg).unwrap();
        assert_eq!(p.id, "p1");
        assert_eq!(k, "k1");
    }
    #[test]
    fn resolve_asr_empty_key_uses_pool() {
        let mut cfg = crate::config::default_config();
        cfg.keys = vec!["pool-key".into()];
        cfg.asr_profiles = vec![crate::config::AsrProfile {
            id: "p1".into(), name: "n".into(), provider: "zhipu".into(), api_key: "".into(), base_url: String::new(),
        }];
        let (_, k) = resolve_engine(&cfg).unwrap();
        assert_eq!(k, "pool-key");
    }
}

// R1 重转编排已归位 pipeline/rerun.rs(批4): 会话驱动用 model::transcribe_session,
// 业务(入队投影/结算回写/find_by_ts)在 pipeline 域。

/// 引擎会话驱动器(spawn_session / rerun 共用)——模型域能力本体:
/// 按档案分派引擎并跑完整个会话(连接→Feed*→Finish→恰好一次结算), 事件经 on_event 报出。
/// 批4 起 rerun 编排(pipeline/rerun.rs)也经此驱动, 业务桥由调用方注入。
pub async fn transcribe_session<E: Fn(AsrEvent) + Send + 'static>(provider: String, ctx: EngineCtx, rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>, on_event: E) {
    match provider.as_str() {
        "zhipu" => zhipu::Zhipu.run(ctx, rx, on_event).await,
        // 本地网关(local-asr/gateway.py): 无鉴权, 走 base_url;
        // 热词经首帧 context 注入(网关同时用于流式与二遍全句重解)
        "local" => local::LocalGateway.run(ctx, rx, on_event).await,
        // 内置引擎(transcribe.cpp 进程内): 外层循环伪流式, 见 native.rs 文件头
        "native" => native::Native.run(ctx, rx, on_event).await,
        _ => doubao::Doubao.run(ctx, rx, on_event).await,
    }
}

pub fn transcribe(
    app: tauri::AppHandle,
    provider: String,
    api_key: String,
    base_url: String,
    hotwords: Vec<String>,
    handoff: HandoffBox,
    rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>,
    gen: u64,
) {
    crate::log::elog(&format!("[session] spawn provider={provider} key_len={} hotwords={}", api_key.len(), hotwords.len()));
    // C35: 会话跑在专用 tokio runtime 的独立线程——实测挂在 tauri::async_runtime 的任务
    // 会整体停止被 poll(收尾三 arm 含 3s watchdog 全静默), 与 tauri runtime 调度隔离
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("session rt");
        rt.block_on(async move {
        // 统一事件桥: Result 触发后处理(纠错→LLM→交付→历史), 交接数据从会话箱 take
        let app_for_ctx = app.clone();
        let emit = move |ev: AsrEvent| {
            let (tag, payload) = match ev {
                    AsrEvent::Partial(t) => {
                        // 流式文字按 gen 归属写入该段(串台修复)。gen 由会话 spawn 时
                        // 传入(录音中交接箱还是空的——不能从 handoff 读)。
                        if gen != 0 {
                            crate::core::segment_stream(gen, &t);
                        }
                        ("asr-partial", t)
                    }
                AsrEvent::Result(t) => {
                    // 分段队列(用户定则): 结果不在这里直接跑后处理, 而是入队, 由队列的单
                    // worker 串行执行 —— 交付顺序恒等于录音顺序; 同时避免并行段互相结算
                    // 全局单槽的粘贴事务(paste_tx::PENDING)导致前一段只进剪贴板。
                    let ho = handoff.lock().unwrap().take();
                    let id = crate::pipeline::submit_live(&app, t.clone(), ho);
                    crate::log::elog(&format!("[queue] asr-result 入队 id={id} queue_busy={}", crate::core::busy()));
                    ("asr-result", t)
                }
                AsrEvent::NoSpeech(t) => {
                    // 空转写(没听清/全程没声音): 不是失败 —— 只写一条历史 + 浮窗提示 2.5s 后收起,
                    // 不进队列、不留常驻状态。旧实现(1cbc9d8^ engines.rs:85)就是这个语义；
                    // 队列化时误把它当失败段, 导致每次空录音都在浮窗留一个"识别失败"永久挂着(issue #6)。
                    let ho = handoff.lock().unwrap().take();
                    let app2 = app.clone();
                    let msg = t.clone();
                    std::thread::spawn(move || {
                        let _ = crate::pipeline::record_no_speech(&app2, ho, &msg);
                    });
                    // 提示走 msg 通道(浮窗按一次性提示显示 2.5s), 不走 err(那是失败条)
                    ("asr-nospeech", t)
                }
                AsrEvent::Error(t) => {
                    // 真失败(连接失败/请求失败/中断): 该段以 Failed 状态入队。
                    // 失败留痕的唯一闭环在 submit_failed(落盘音频 + 写历史的时机由它
                    // 判定): 录音中途失败时交接箱还没写(ho=None), 只在段上记原因,
                    // 等松手带着完整音频收尾; 松手后失败则当场落盘+写历史。
                    // 与 NoSpeech 的区别: 这里可能有已识别的文本需要救, 才值得常驻可重试
                    let ho = handoff.lock().unwrap().take();
                    let app2 = app.clone();
                    let msg = t.clone();
                    let id = crate::pipeline::submit_failed(&app2, msg, ho, gen);
                    crate::log::elog(&format!("[queue] asr-error 失败段入队 id={id}"));
                    ("asr-error", t)
                }
            };
            // HUD 唯一入口: 这里只报事实(回显/提示/错误), 显示成什么样由 hud.rs 决定。
            // 旧写法是各层直接改同一份共享快照, 已全部收敛到 hud 模块的接口。
            match tag {
                "asr-nospeech" => crate::core::emit(crate::core::AppEvent::NoSpeech(payload.clone())),
                "asr-error" => crate::core::emit(crate::core::AppEvent::Error(payload.clone())),
                // asr-partial: 已在事件分派处按 gen 直写 core::engine_partial
                // asr-result: 队列/阶段由 hud 的 poll 现算, 不需要在这里写状态
                _ => {}
            }
        };
        // 内置引擎(native): 解析模型路径与节拍(其余引擎这两个字段为空/默认)
        let (model_path, partial_tick_secs, language, rerun) = if provider == "native" {
            let cfg = crate::config::get_config(app_for_ctx.clone()).unwrap_or_else(|_| crate::config::default_config());
            (
                native::model_path(&app_for_ctx, &cfg).display().to_string(),
                cfg.builtin_engine.chunk_size_sec,
                native::language_opt(&cfg),
                false,
            )
        } else {
            (String::new(), 1.0, None, false)
        };
        let ctx = EngineCtx { api_key, base_url, hotwords, model_path, partial_tick_secs, language, rerun, gen };
        transcribe_session(provider, ctx, rx, emit).await;
        });
    });
}
