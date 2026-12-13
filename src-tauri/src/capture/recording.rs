// 录音会话(闭包架构): 会话=一次按住→松开的完整生命周期。
// 全部会话状态(采集/命令通道/起点/焦点快照/交接箱/录音桥线程)收进 RecordingSession,
// 会话结束=结构体 drop=取消令牌置位=附属物(定时器/音量循环/桥线程)随之失效。
// 无会话级全局 static; stop/abort 共用同一清理路径, 不存在"错误分支跳过清理"。
//
// # 音频怎么进引擎(2026-12-13 定稿)
//
//   采集回调 ─200ms 分片→ std mpsc(atx/arx) ─录音桥→ 引擎命令通道(无界) ← ctrl_stop 的 Finish
//
// - 引擎命令通道无界: 发送永不阻塞、永不丢帧(曾是有界 64 片=12.8s: 引擎落后时
//   录音桥与松手线程两个发送者排队, Finish 被插到积压音频中间, 引擎读到 Finish
//   即收尾——157s 录音只转出 89s)。
// - Finish 只有一个发送者(ctrl_stop), 且在 join 录音桥之后发出: 全部音频帧
//   (含最后不足 200ms 的尾音)已进通道, Finish 严格排在它们之后。
// - 录音桥的退出方式二选一: 正常停止=分片通道关闭(Recording::stop 取走发送端),
//   桥把余量送完自然退出; 取消中止=aborted 置位, 桥立即丢弃余量退出并发出
//   唯一一条 Abort(在飞计算另由 model::interrupt_recognition 打断)。
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc as ttx;

/// 最近一次会话的代际(stop 时写入; 转写中 Esc 兜底取消用——审计#4)
pub(crate) static LAST_GEN: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);

use crate::capture::audio;
use crate::capture;
use crate::model;
use crate::pipeline;
use crate::config::{self, Config};
use crate::capture::key::{esc_listen_begin, esc_listen_end};
use crate::{log, AppState};

/// 一次录音会话的完整状态——生命周期与按住-松开严格一致
pub struct RecordingSession {
    pub rec: audio::Recording,
    cmd_tx: ttx::UnboundedSender<model::Cmd>,
    started_at: std::time::Instant,
    focus: capture::FocusLock,
    gen: u64,
    /// 交接箱: stop 写入, 引擎 Result 到达时 take——会话数据随会话管道流动
    handoff: Arc<Mutex<Option<pipeline::SessionHandoff>>>,
    /// 屏幕上下文截图（开关开启时由录音开始的后台线程写入；采集未完成/失败为 None）
    screenshot: Arc<Mutex<Option<std::path::PathBuf>>>,
    /// 录音桥线程: 结束会话时 join——保证音频帧全部进了引擎通道之后才发 Finish
    bridge: Option<std::thread::JoinHandle<()>>,
    /// 取消中止标志(只有 ctrl_abort 置位)。与 rec.cancel 分工: cancel=会话结束让
    /// 附属物失效(正常停止也置位); aborted=让录音桥丢弃余量并发 Abort(正常停止不置位)
    aborted: Arc<std::sync::atomic::AtomicBool>,
}

/// finish() 的交接物: 会话数据 + 引擎命令通道 + 交接箱 + 录音桥句柄
pub struct SessionEnd {
    pub ho: pipeline::SessionHandoff,
    pub cmd_tx: ttx::UnboundedSender<model::Cmd>,
    pub handoff: Arc<Mutex<Option<pipeline::SessionHandoff>>>,
    pub bridge: Option<std::thread::JoinHandle<()>>,
}

impl RecordingSession {
    /// 正常结束采集, 取出会话全部交接物。
    /// 先停采并补发尾音(分片通道随之关闭)——录音桥把余量送完后自然退出,
    /// 调用方 join 桥线程再发 Finish。rec 在此 drop → cancel 置位 → 定时器/音量循环随之失效
    fn finish(self, engine: &str) -> SessionEnd {
        let duration_ms = self.started_at.elapsed().as_millis() as u64;
        let mut rec = self.rec;
        rec.stop(true);
        // 采集诊断: 每个会话都记"采到多少/峰值多少"——区分"采到静音"与"根本没采到"
        // (此前只有引擎侧日志, 出现 len=0 时无法判断是采集问题还是服务端问题)
        let (cap_total, cap_chunks, cap_peak) = rec.stats();
        crate::log::elog(&format!(
            "[audio] 会话采集: bytes={cap_total} chunks={cap_chunks} peak={cap_peak:.4} 按住时长={duration_ms}ms"
        ));
        let pcm = rec.take_pcm();
        drop(rec);
        SessionEnd {
            ho: pipeline::SessionHandoff {
                audio_path: None,
                pcm: std::sync::Arc::new(pcm),
                focus: self.focus,
                duration_ms,
                engine: engine.to_string(),
                gen: self.gen,
                screenshot: self.screenshot.lock().unwrap().clone(),
            },
            cmd_tx: self.cmd_tx,
            handoff: self.handoff,
            bridge: self.bridge,
        }
    }

    /// 取消中止(Esc): 置位 aborted(录音桥见状丢弃余量退出并发 Abort), 停采,
    /// 残余丢弃(不补发尾音)。返回桥线程句柄由调用方 join。
    fn abort(self) -> Option<std::thread::JoinHandle<()>> {
        self.aborted.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut rec = self.rec;
        rec.stop(false);
        drop(rec);
        self.bridge
    }
}

/// 录音桥一轮循环的结果
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BridgeOutcome {
    /// 分片通道关闭(发送端全部交出)=录音正常结束, 余量已全部送进引擎通道
    Drained,
    /// 取消中止: 余量丢弃
    Aborted,
    /// 引擎通道已关闭(引擎会话先死), 停止喂入
    EngineClosed,
}

/// 录音桥主体(采集分片 → 引擎 Feed), 不依赖线程与设备, 可单测。
///
/// 逐片 `recv`, 每片先看 aborted 再转发: 引擎通道无界, 转发不阻塞也不丢帧,
/// 所以通道里的音频顺序 == 采集顺序。recv 返回 Err(分片通道关闭)即全部送达。
pub(crate) fn bridge_pump(
    arx: &mpsc::Receiver<Vec<u8>>,
    cmd_tx: &ttx::UnboundedSender<model::Cmd>,
    aborted: &std::sync::atomic::AtomicBool,
) -> BridgeOutcome {
    use std::sync::atomic::Ordering;
    loop {
        if aborted.load(Ordering::SeqCst) {
            return BridgeOutcome::Aborted;
        }
        let chunk = match arx.recv() {
            Ok(c) => c,
            Err(_) => {
                // 关闭与中止并发: 停采先让 recv 返回, 以 aborted 为准
                return if aborted.load(Ordering::SeqCst) {
                    BridgeOutcome::Aborted
                } else {
                    BridgeOutcome::Drained
                };
            }
        };
        if aborted.load(Ordering::SeqCst) {
            return BridgeOutcome::Aborted; // recv 阻塞期间被取消: 手里这一片也不转发
        }
        if cmd_tx.send(model::Cmd::Feed(chunk)).is_err() {
            log::elog("[bridge] 引擎通道已关闭, 停止喂入(余量音频丢弃)");
            return BridgeOutcome::EngineClosed;
        }
    }
}

/// 录音桥线程: 跑 bridge_pump; 取消中止时补发唯一一条 Abort(引擎据此丢弃本会话, 不结算)
fn spawn_bridge(
    arx: mpsc::Receiver<Vec<u8>>,
    cmd_tx: ttx::UnboundedSender<model::Cmd>,
    aborted: Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        if bridge_pump(&arx, &cmd_tx, &aborted) == BridgeOutcome::Aborted {
            let _ = cmd_tx.send(model::Cmd::Abort);
        }
    })
}

/// 录音中实时音量 → hud 浮窗; 持会话取消令牌, 会话结束后自动退出。
/// 顺带承担"录音中静音提醒"(用户要求: 没听清不该等松手才说, 过程中就该知道):
/// level 是 RMS 0-1000 定点; 连续约 2.5s(21 帧 × 120ms)低于阈值就提示一次,
/// 之后只要重新出现声音就复位(下一次静音还能再提示)。
fn spawn_level_loop(app: tauri::AppHandle, cancel: Arc<std::sync::atomic::AtomicBool>, level: Arc<std::sync::atomic::AtomicU32>) {
    tauri::async_runtime::spawn(async move {
        let mut silent_frames: u32 = 0;
        let mut warned = false;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            let lv = level.load(std::sync::atomic::Ordering::SeqCst);
            crate::core::session_level(lv);
            // 静音阈值: RMS 定点 < 2。实测该阈值必须贴着 0——
            // 用户的 USB 麦克风(DJI Wireless Mic)电平很低: 正常说话时 peak 只有 0.06,
            // 阈值 10 会在真的说话时也报"还没听到声音"(误报, 实测日志)。
            if lv < 2 {
                silent_frames += 1;
                if silent_frames == 21 && !warned {
                    warned = true;
                    crate::log::log(&app, "录音中静音提醒: 已连续 2.5s 无输入电平");
                    crate::core::emit(crate::core::AppEvent::Notify("⚠️ 还没听到声音".into()));
                }
            } else {
                silent_frames = 0;
                warned = false;
            }
        }
    });
}

/// B5 超长截断: 持会话取消令牌——会话结束(停止/中止)即失效, 定时器醒来后不会操作已结束的会话。
/// 到期后**只发信号**(send_autostop), 决策与执行统一走协调器→效果线程——
/// 不再直调 ctrl_stop: 直调会绕过协调器, 其 recording 记忆与现实分叉,
/// 超长截断后的下一次按住会被吞掉(哑火一次), 见协调器 AutoStopDue 注释。
fn spawn_max_timer(app: tauri::AppHandle, secs: u32, cancel: Arc<std::sync::atomic::AtomicBool>) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(secs as u64));
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            return; // 会话已结束, 本定时器作废
        }
        log::log(&app, "B5: 录音超长, 发自动截断信号(走协调器)");
        crate::send_autostop();
        crate::core::emit(crate::core::AppEvent::Notify("⚠️ 录音已达上限, 自动截断".into()));
    });
}

/// 会话清理: stop/abort 共用——提示音一个不漏。
/// Esc 监听不再在这里关(R2): 正常 stop 后段还在途(取消窗口=到交付完成),
/// 由段终态出队/NoSpeech 时的 esc_maybe_end() 收尾; abort/太短路径同样
/// 调 esc_maybe_end(它自己判断队列与录音态)。
fn session_cleanup(app: &tauri::AppHandle, cue: Option<crate::capture::feedback::Cue>) {
    esc_maybe_end();
    if let Some(cue) = cue {
        let _ = config::get_config(app.clone()).map(|c| {
            if c.audio_feedback {
                crate::capture::feedback::play_on_main(app, cue);
            }
        });
    }
}

/// 录音开始的可见反馈: 显示浮窗（放在目标显示器上；与截图共用同一个目标，见 capture_target）。
///
/// 位置规则不变（屏幕底部居中，按 overlay_position），只是"哪块屏"跟随目标窗口，
/// 不再跟随鼠标——多屏时浮窗和截图不会再指向两个不同的东西。
fn show_recording_ui(app: &tauri::AppHandle, display: &crate::ui::DisplayTarget) {
    crate::ui::recording_started(app, display);
}

// 试音三命令已归位 commands.rs(装配壳): command 是 Tauri 装配层概念, 域内只留状态机。

pub fn ctrl_start(app: tauri::AppHandle, state: &std::sync::Mutex<AppState>) -> Result<(), String> {
    // C54: 录制期间绑定已真注销(suspend), 触发不可达——此守卫防御性保留
    let mut cfg: Config = config::get_config(app.clone())?;
    let (profile, key) = model::resolve_engine(&cfg)?;
    {
        let st = state.lock().unwrap();
        if st.session.is_some() {
            return Err("已在录音中".into());
        }
    }
    // 权限总检查: 没有麦克风权限就不开录——直接说清缺什么、去哪儿开
    // (否则表现为"看起来在录音, 实际采到全零", 用户实测过这种困惑)
    if !crate::capture::permissions::mic_granted() {
        let msg = match crate::capture::permissions::mic_status_code() {
            0 => "麦克风权限未授予: 系统设置 → 隐私与安全性 → 麦克风",
            1 => "麦克风权限受限: 系统设置 → 隐私与安全性 → 麦克风",
            _ => "麦克风权限被拒绝: 请在 系统设置 → 隐私与安全性 → 麦克风 中允许",
        };
        log::elog(&format!(
            "[perm] 录音被拒绝: 麦克风未授权({})",
            crate::capture::permissions::mic_status_text()
        ));
        crate::core::emit(crate::core::AppEvent::Notify(msg.into()));
        return Err(msg.into());
    }
    let mic = audio::resolve_mic(&app, &mut cfg);
    let mic_name = mic.clone();
    // 引擎命令通道无界: 录音桥转发永不阻塞(=录音不因引擎落后而卡), 永不丢帧
    let (tx, rx) = ttx::unbounded_channel::<model::Cmd>();
    let (atx, arx) = mpsc::channel::<Vec<u8>>();
    // 音频自愈(Handy recorder.rs): open 失败重解析设备重试一次
    let rec = match audio::start_input(mic.clone(), atx.clone()) {
        Ok(r) => r,
        Err(first_err) => {
            log::elog(&format!("[audio] open 失败: {first_err}, 清缓存重试一次"));
            audio::invalidate_mic_cache();
            let mic = audio::resolve_mic(&app, &mut cfg);
            std::thread::sleep(std::time::Duration::from_millis(120));
            match audio::start_input(mic, atx) {
                Ok(r) => r,
                Err(e) => {
                    let perm = {
                        let m = e.to_lowercase();
                        m.contains("permission") || m.contains("denied") || m.contains("0x80070005")
                    };
                    if perm {
                        // 前端无监听通道(C43b): 权限事实走日志+主窗轮询 check_permissions
                        crate::log::elog(&format!("[audio] 麦克风权限被拒: {e}"));
                    }
                    return Err(e);
                }
            }
        }
    };
    // 交接箱: 会话作用域——stop 写, 引擎 Result 读(唯一交接点, 无全局)
    let handoff = Arc::new(Mutex::new(None));
    let focus = capture::FocusLock::snapshot();
    // 会话代在引擎 spawn 前分配(事件桥要从第一帧起就把流式文字归属到本段)
    let gen = pipeline::SESSION_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    // 在途登记在 spawn 时(不是松手时): 引擎会话从 spawn 到 Result 全程在途——
    // 录音中 snapshot 从 engine_gens 找本段的流式文字, 松手才登记的话
    // 录音中回显读不到(真机: 录音中不显示, 松手才出字)
    crate::core::open_live_segment(gen);
    model::transcribe(
        app.clone(),
        profile.provider.clone(),
        key,
        profile.base_url.clone(),
        crate::model::budget_hotwords(&cfg.dict),
        handoff.clone(),
        rx,
        gen,
    );
    let cmd_tx = tx.clone();
    let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // 录音桥(分片 → 引擎 Feed): 无界通道, 转发不阻塞不丢帧; 退出见文件头"音频怎么进引擎"
    let bridge = Some(spawn_bridge(arx, cmd_tx, aborted.clone()));
    let cancel = rec.cancel.clone();
    let level = rec.level_handle();
    // 屏幕上下文: 按下时探测一次活动目标（焦点窗口 → 指针窗口 → 指针所在屏），
    // 截图与浮窗共用；采集编排在 screen_context(阶段A 第2步下沉), 这里只拿结果槽
    let target = crate::capture::active_target::detect_active_target();
    let shot_slot = crate::capture::screen::spawn_session_capture(&app, &target, &cfg.detect_active_target);
    {
        let mut st = state.lock().unwrap();
        st.engine_mirror = Some(tx.clone());
        st.session = Some(RecordingSession {
            rec,
            cmd_tx: tx,
            started_at: std::time::Instant::now(),
            focus,
            gen,
            handoff,
            screenshot: shot_slot,
            bridge,
            aborted,
        });
    }
    esc_listen_begin();
    // 按下即显示浮窗（截图在后台进行，不参与显示顺序）
    show_recording_ui(&app, &target.display);
    spawn_level_loop(app.clone(), cancel.clone(), level);
    // 自测钩子: VOICEMAC_AUTOTEST_MAX_SECS 覆盖超长上限(不改用户配置),
    // 供 timelimit 模式验证"自动截断→可立即再录"的状态机闭环
    let hook = std::env::var("VOICEMAC_AUTOTEST_MAX_SECS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok());
    let max_secs = hook.unwrap_or(cfg.max_recording_seconds);
    if max_secs > 0 {
        // 生产值保留下限防御(防手滑配 1s 截断); 测试钩子显式注入则忠实执行
        let secs = if hook.is_some() { max_secs } else { max_secs.max(10) };
        spawn_max_timer(app.clone(), secs, cancel);
    }
    log::log(&app, &format!("录音开始 engine={} mic={:?}", profile.provider, mic_name));
    crate::ui::refresh_status(&app);
    if cfg.audio_feedback {
        crate::capture::feedback::play_on_main(&app, crate::capture::feedback::Cue::Start);
    }
    Ok(())
}

/// 停止: 无论走哪条分支(正常/太短丢弃), 清理路径唯一且必走
fn profile_name_of(app: &tauri::AppHandle) -> String {
    config::get_config(app.clone())
        .ok()
        .and_then(|c| c.asr_profiles.iter().find(|p| p.id == c.active_asr_id).cloned())
        .map(|p| p.provider)
        .unwrap_or_default()
}

/// 松手时引擎已死(录音中途报错退出): 完整音频随 ho 在手。留痕走 submit_failed
/// 的唯一闭环(落盘 WAV + 一条失败历史 + 段转 Failed 可重试); reason=引擎中途死亡时
/// 记在段上的原因, 没有则用默认文案。失败提示补发给浮窗——录音中的错误提示被
/// 展示保护规则压下过, 用户到这里才知道这一段没转成。
fn close_dead_engine(app: &tauri::AppHandle, gen: u64, reason: Option<String>, ho: pipeline::SessionHandoff) {
    let reason = reason.unwrap_or_else(|| "引擎会话异常中断".to_string());
    crate::pipeline::submit_failed(app, reason.clone(), Some(ho), gen);
    crate::core::emit(crate::core::AppEvent::Error(reason));
}

pub fn ctrl_stop(app: tauri::AppHandle, state: &std::sync::Mutex<AppState>) -> Result<(), String> {
    let sess = {
        let mut st = state.lock().unwrap();
        st.session.take()
    };
    let Some(sess) = sess else {
        return Err("未在录音中".into());
    };
    let engine = profile_name_of(&app);
    // 尾音缓冲(Handy extra_recording_buffer_ms 等价): 可感知取消的分片睡眠, 期间采集继续
    let tail = config::get_config(app.clone()).map(|c| c.extra_tail_ms).unwrap_or(0).min(2000);
    if tail > 0 {
        for _ in 0..(tail / 20) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    let SessionEnd { ho, cmd_tx, handoff, bridge } = sess.finish(&engine);
    // 等录音桥把全部音频帧(含最后不足 200ms 的尾音)送进引擎通道: 无界通道转发不阻塞,
    // 分片通道已关闭, 这里微秒级返回。Finish 因此严格排在全部 Feed 之后。
    if let Some(b) = bridge {
        let _ = b.join();
    }
    // B3 判据=实际音频字节数(默认 0.3s): duration_ms 含引擎/采集启动开销,
    // 200ms 的音频会因 duration 达到 300ms 被误判为有效语音而交付。
    // D5: 下限接配置 min_recording_seconds(16k mono i16le = 32000 B/s),
    // floor 0.05s 与 serde 缺字段保护一致; 旧实现硬编码 9600B, 配置形同摆设。
    let min_secs = config::get_config(app.clone())
        .map(|c| c.min_recording_seconds)
        .unwrap_or(0.3)
        .max(0.05);
    let min_bytes = (min_secs * 32000.0) as usize;
    // 太短丢弃路径也要把段收掉(段已诞生, 不能留在列表里)
    if ho.pcm.len() < min_bytes {
        // B3 太短: Abort 引擎(关 WS 无交付), 交接箱不写 → post_process 不会跑。
        // 同时打断可能已经进入首步计算的这一条(与 ctrl_abort 一致): 极短按时引擎
        // 往往已握着流租约算上了, 不打断会拖慢下一条拿租约。
        let _ = cmd_tx.send(model::Cmd::Abort);
        crate::model::interrupt_recognition(ho.gen);
        crate::core::segment_discard(ho.gen);
        // 录音事实复位——太短也是"录完了"。必须在 session_cleanup 之前:
        // esc_maybe_end 判据含 !session_recording(), 不复位则 Esc 监听也泄漏。
        // 曾漏此行: 连续短按后 core.recording 卡 true, UI 显示"录音中"不消失
        // 直到下一次正常长度录音结束(2026-12-06 真机, 7 次短按卡 26s)。
        crate::core::session_ended();
        session_cleanup(&app, None);
        crate::ui::dismiss(&app);
        log::log(&app, &format!("录音太短已丢弃 {}ms", ho.duration_ms));
        return Err("录音太短已丢弃".into());
    }
    // 交接箱写入(引擎 Result 到达时 take) + 引擎收尾
    {
        let mut st = state.lock().unwrap();
        st.last_audio = ho.audio_path.clone();
    }
    *LAST_GEN.lock().unwrap() = Some(ho.gen);
    *handoff.lock().unwrap() = Some(ho.clone());
    // 松手: 段状态推进 Recording→Transcribing(引擎在途, 等 Result)。
    // 终态推进在 submit_live/record_no_speech/submit_failed 各自完成。
    // 审计#2: Finish 发不出去=引擎会话已死(接收端 drop)。无界通道的发送只会因对端
    // 关闭而失败, 即引擎在录音中途就报错退出了(如 model busy)。此时完整音频在手,
    // 不能跟着蒸发(2026-12-13 真机: 99.9s 录音既无历史也无音频文件)——交给
    // submit_failed 一次闭环: 落盘 WAV + 写一条失败历史 + 段转 Failed(可带音频重试)。
    // 失败原因取引擎中途死亡时记在段上的那条(没有则用默认), 历史只写这一条。
    //
    // 判"已死"不能只看发送失败: 引擎报完错到接收端 drop 之间有一个极小窗口,
    // 期间 Finish 发得出去却永远不会被读——段上已记着引擎的死因, 一并按已死处理
    // (那条 Finish 无人读, 无害)。
    let gen = ho.gen;
    let duration_ms = ho.duration_ms;
    let dead_reason = crate::core::segment_reason(gen);
    let sent = cmd_tx.send(model::Cmd::Finish).is_ok();
    match (sent, dead_reason) {
        (true, None) => crate::core::segment_engine_waiting(gen),
        (false, reason) => {
            crate::log::elog("[recording] Finish 发送失败: 引擎会话已死, 音频落盘并留失败段");
            close_dead_engine(&app, gen, reason, ho);
        }
        (true, Some(reason)) => {
            crate::log::elog("[recording] 引擎已在录音中途死亡, Finish 无人读取: 音频落盘并留失败段");
            close_dead_engine(&app, gen, Some(reason), ho);
        }
    }
    session_cleanup(&app, Some(crate::capture::feedback::Cue::End));
    log::log(&app, &format!("录音结束 {:.1}s", duration_ms as f64 / 1000.0));
    // 松手 = 告诉 HUD 一个事实:"这一条录完了"。阶段/文案/延时全部由 HUD 自己决定;
    // 这里不再直接改快照, 也不再重复 show 窗口(重复 show 就是用户看到的"瞬间消失再出现")。
    crate::ui::recording_ended(&app);
    crate::ui::refresh_status(&app);
    Ok(())
}

/// R2: 取消最近一个在途段(效果分派入口)。核心判定在 cancel_latest_gen(可单测)。
pub fn ctrl_cancel_queued(_app: &tauri::AppHandle) -> Result<(), String> {
    if cancel_latest_gen().is_none() {
        log::elog("[queue] Esc: 无在途段, 忽略");
    }
    Ok(())
}

/// 取消目标 = 最新一个未终态 live 段(段一生单列表后只有这一个来源:
/// rev 找最新; Recording/引擎在途/Queued/Settling 都算"未终态")。
/// 标记进 CANCELLED_GENS, 消费由 post_process 两道闸完成(短路或拦交付)。
fn cancel_latest_gen() -> Option<u64> {
    let gen = crate::core::latest_live_gen();
    if let Some(g) = gen {
        crate::pipeline::mark_cancelled(g);
        log::elog(&format!("[queue] Esc: 已标记取消段 gen={g}"));
        crate::core::emit(crate::core::AppEvent::Notify("已取消".into()));
    }
    gen
}

/// R2: Esc 监听收尾的统一判据——"既没在录音, 队列也没活"才真正停监听。
/// 旧实现把监听窗口绑在录音期(松手即停), 而取消窗口是"到交付完成",
/// 两个窗口不一致导致用户的 Esc 永远没人听(R2 根因)。
/// 调用点: 段终态出队/NoSpeech/abort/太短丢弃。
pub fn esc_maybe_end() {
    if !crate::core::busy() && !crate::core::session_recording() {
        esc_listen_end();
    }
}

pub fn ctrl_abort(app: &tauri::AppHandle, state: &std::sync::Mutex<AppState>) -> Result<(), String> {
    let sess = {
        let mut st = state.lock().unwrap();
        st.session.take()
    };
    // 中止=会话终结: 事实必须复位(core 化后 abort 与 stop 同样有义务清 recording,
    // 否则 Esc 后"在录"残留为真, 投影层(浮窗/托盘)全部显示错——timelimit e2e 断言4 抓获)
    crate::core::session_ended();
    // 转写中 esc: 标记本代被取消——若 Result 已在途, 交付层据此跳过粘贴
    if let Some(s) = sess.as_ref() {
        pipeline::mark_cancelled(s.gen);
    } else {
        // 审计#4: session 已 take(Result 在途/post_process 已跑)——用最近一代 gen 兜底取消
        if let Some(g) = LAST_GEN.lock().unwrap().take() {
            pipeline::mark_cancelled(g);
        }
    }
    // 会话 drop=cancel 置位; 无论有无会话, 清理路径一致
    if let Some(s) = sess {
        let gen = s.gen;
        // 录音中的段随会话终结: Abort 不结算(契约: 丢弃), 段必须就地删除——
        // 否则它永远停在 Recording: busy/engine_pending 恒真, 浮窗不收、Esc 监听不退。
        crate::core::segment_discard(gen);
        // 打断在飞计算: 引擎循环阻塞在 feed() 里时收不到 Abort 命令, 靠取消令牌
        // 在解码步之间轮询返回(按 gen 精确命中, 不误伤排队中的前后会话)
        crate::model::interrupt_recognition(gen);
        // 置位 aborted → 录音桥丢弃余量退出并发 Abort; 等它退完(微秒~一片分片)
        if let Some(b) = s.abort() {
            let _ = b.join();
        }
    } else {
        crate::model::cancel_current(app);
    }
    session_cleanup(app, None);
    crate::core::emit(crate::core::AppEvent::Notify("已取消".into()));
    crate::ui::dismiss(app);
    crate::ui::refresh_status(app);
    log::log(app, "录音取消(esc)");
    Ok(())
}

#[cfg(test)]
mod tests {
    // 已搬函数的用例随迁(阶段A 第2步): budget_hotwords→dict.rs, resolve_asr→engine/mod.rs, wav_data_chunk→history.rs
    // Esc 取消链的用例在 gap_tests(需 core 会话锁互斥)
}

#[cfg(test)]
mod gap_tests {
    use crate::config::Config;
    use crate::core::TEST_SESSION_LOCK;

    #[test]
    fn min_bytes_floor_never_zero() {
        // D5: 太短判据 = min_recording_seconds × 32000 B/s; default_config() 0.3s → 9600B(与旧硬编码等值);
        // derive Default/serde 缺字段时为 0.0 → floor 0.05s(1600B), 判据永不失效
        assert_eq!(Config::default().min_recording_seconds, 0.0, "derive Default 无默认时长");
        assert_eq!(crate::config::default_config().min_recording_seconds, 0.3);
        assert_eq!((0.3f64 * 32000.0) as usize, 9600);
        assert_eq!((0.0f64.max(0.05) * 32000.0) as usize, 1600, "floor 0.05s");
    }

    /// Esc 取消链三用例: 引擎在途未入队(本修复的核心场景)/多引擎在途取最新/
    /// 无在途段 no-op。核心判定已抽为 cancel_latest_gen(无 AppHandle 依赖, 可单测)。
    #[test]
    fn esc_cancel_targets_engine_pending_before_queue() {
        let _g = TEST_SESSION_LOCK.lock().unwrap();
        crate::core::test_reset();
        crate::pipeline::clear_cancelled_for_test();
        // 场景: 队列里有一个 Queued 段(gen=7), 引擎在途一个更新的会话(gen=9, 未入队)。
        // Esc 应取消 gen=9(最新), 而不是队列里的 7
        crate::core::test_enqueue(crate::core::SegState::Queued, 7);
        crate::core::open_live_segment(9);
        let hit = crate::capture::recording::cancel_latest_gen();
        assert_eq!(hit, Some(9), "取消最新引擎会话");
        assert!(crate::pipeline::is_cancelled(9), "取消最新引擎会话");
        assert!(!crate::pipeline::is_cancelled(7), "旧段不动");
    }

    #[test]
    fn esc_cancel_falls_back_to_queue_when_no_engine_pending() {
        let _g = TEST_SESSION_LOCK.lock().unwrap();
        crate::core::test_reset();
        crate::pipeline::clear_cancelled_for_test();
        crate::core::test_enqueue(crate::core::SegState::Queued, 3);
        let hit = crate::capture::recording::cancel_latest_gen();
        assert_eq!(hit, Some(3), "引擎收尾后回退到队列段");
        assert!(crate::pipeline::is_cancelled(3));
    }

    #[test]
    fn esc_cancel_noop_when_idle() {
        let _g = TEST_SESSION_LOCK.lock().unwrap();
        crate::core::test_reset();
        crate::pipeline::clear_cancelled_for_test();
        assert_eq!(crate::capture::recording::cancel_latest_gen(), None, "空转无副作用");
    }
}

/// 录音桥(采集分片 → 引擎 Feed)的顺序与退出契约。真机的 ctrl_stop/ctrl_abort 需要
/// 麦克风与 AppHandle, 这里把其中可判定的部分抽成 bridge_pump 直接验证。
#[cfg(test)]
mod bridge_tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    /// 读出引擎通道里的全部命令(不等待)
    fn take_all(rx: &mut ttx::UnboundedReceiver<model::Cmd>) -> Vec<model::Cmd> {
        let mut v = Vec::new();
        while let Ok(c) = rx.try_recv() {
            v.push(c);
        }
        v
    }

    /// 正常停止: 分片通道关闭(Recording::stop 取走发送端) → 桥把全部帧、含最后
    /// 不足 200ms 的尾音片, 按序送进引擎通道 → ctrl_stop join 桥线程之后才发 Finish。
    /// 断言引擎按序读到: 3 个整片 + 1 个尾音片 + Finish, 其后没有任何音频。
    #[test]
    fn normal_stop_all_frames_including_tail_then_finish_last() {
        let (atx, arx) = mpsc::channel::<Vec<u8>>();
        let (tx, mut rx) = ttx::unbounded_channel::<model::Cmd>();
        let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let bridge = spawn_bridge(arx, tx.clone(), aborted);
        // 采集侧: 3 个整片(每片 200ms=6400B) + 最后一片不足 200ms
        for i in 0..3u8 {
            atx.send(vec![i; 6400]).unwrap();
        }
        atx.send(vec![3; 1100]).unwrap();
        drop(atx); // = Recording::stop(true): 分片发送端被取走
        bridge.join().unwrap(); // = ctrl_stop 等桥线程排空
        tx.send(model::Cmd::Finish).unwrap(); // 然后才发 Finish
        let got = take_all(&mut rx);
        assert_eq!(got.len(), 5, "3 整片 + 尾音 + Finish");
        for (i, c) in got.iter().take(4).enumerate() {
            match c {
                model::Cmd::Feed(b) => {
                    assert_eq!(b.len(), if i < 3 { 6400 } else { 1100 });
                    assert!(b.iter().all(|&x| x == i as u8), "第 {i} 片内容=采集顺序");
                }
                _other => panic!("前 4 条必须都是音频"),
            }
        }
        assert!(matches!(got[4], model::Cmd::Finish), "Finish 排在全部音频之后");
        assert!(take_all(&mut rx).is_empty(), "Finish 之后不再有音频");
    }

    /// 引擎落后、积压一大串分片时松手: 桥不丢帧不阻塞, Finish 仍排在全部 Feed 之后
    /// ——2026-12-13 真机事故的反面(有界通道下 Finish 插队, 157s 录音只转出 89s)。
    #[test]
    fn backlog_is_never_dropped_and_finish_goes_last() {
        let (atx, arx) = mpsc::channel();
        let (tx, mut rx) = ttx::unbounded_channel();
        let bridge = spawn_bridge(arx, tx.clone(), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        // 157s 音频 = 785 片, 引擎一拍不取(全部堆在通道里)
        let t0 = Instant::now();
        for _ in 0..785 {
            atx.send(vec![0; 6400]).unwrap();
        }
        drop(atx);
        bridge.join().unwrap();
        assert!(t0.elapsed() < Duration::from_secs(5), "发送端不阻塞: 785 片瞬间入队");
        tx.send(model::Cmd::Finish).unwrap();
        let got = take_all(&mut rx);
        let feeds = got.iter().filter(|c| matches!(c, model::Cmd::Feed(_))).count();
        assert_eq!(feeds, 785, "157s 音频 785 片一片不少");
        assert!(matches!(got.last(), Some(model::Cmd::Finish)), "Finish 排在最后");
    }

    /// 取消中止: 已置位时一片都不转发; 正阻塞在 recv 上的桥在置位+停采后立即
    /// 以 Aborted 返回(不卡死), 且只补发一条 Abort。
    #[test]
    fn abort_discards_backlog_and_returns_promptly() {
        // (a) 置位之后才轮到桥: 余量全丢
        {
            let (atx, arx) = mpsc::channel();
            let (tx, mut rx) = ttx::unbounded_channel();
            for _ in 0..5 {
                atx.send(vec![1; 6400]).unwrap();
            }
            let aborted = std::sync::atomic::AtomicBool::new(true);
            let t0 = Instant::now();
            assert_eq!(bridge_pump(&arx, &tx, &aborted), BridgeOutcome::Aborted);
            assert!(t0.elapsed() < Duration::from_millis(200), "不阻塞");
            assert!(take_all(&mut rx).is_empty(), "余量丢弃, 不进引擎");
        }
        // (b) 桥正阻塞在 recv 上: 置位 → 停采前最后入队的一片也不转发 → 立即退出
        {
            let (atx, arx) = mpsc::channel();
            let (tx, mut rx) = ttx::unbounded_channel();
            let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let bridge = spawn_bridge(arx, tx.clone(), aborted.clone());
            atx.send(vec![1; 6400]).unwrap();
            let t_wait = Instant::now();
            while take_all(&mut rx).is_empty() {
                assert!(t_wait.elapsed() < Duration::from_secs(2), "第一片应很快送达");
                std::thread::sleep(Duration::from_millis(1));
            }
            aborted.store(true, Ordering::SeqCst); // ctrl_abort 置位
            // 停采前最后入队的一片——必须丢弃(桥若恰好此刻已退出, 这片发不进去, 同样到不了引擎)
            let _ = atx.send(vec![2; 6400]);
            drop(atx); // = Recording::stop(false)
            let t0 = Instant::now();
            bridge.join().unwrap();
            assert!(t0.elapsed() < Duration::from_secs(2), "取消不卡死");
            let got = take_all(&mut rx);
            assert_eq!(got.len(), 1, "取消后通道里只有一条 Abort, 没有新的 Feed");
            assert!(matches!(got[0], model::Cmd::Abort));
        }
        // (c) 桥阻塞在 recv, 取消与停采同时发生: 以 aborted 为准
        {
            let (atx, arx) = mpsc::channel();
            let (tx, _rx) = ttx::unbounded_channel();
            let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let aborted_bridge = aborted.clone();
            let (done_tx, done_rx) = mpsc::channel::<BridgeOutcome>();
            std::thread::spawn(move || {
                let _ = done_tx.send(bridge_pump(&arx, &tx, &aborted_bridge));
            });
            std::thread::sleep(Duration::from_millis(50));
            aborted.store(true, Ordering::SeqCst);
            drop(atx);
            let outcome = done_rx.recv_timeout(Duration::from_secs(2)).expect("桥应立即退出");
            assert_eq!(outcome, BridgeOutcome::Aborted);
        }
    }

    /// 引擎先死(接收端 drop): 桥停止喂入并如实报告 EngineClosed, 不静默。
    #[test]
    fn engine_closed_is_reported() {
        let (atx, arx) = mpsc::channel();
        let (tx, rx) = ttx::unbounded_channel();
        drop(rx); // 引擎会话退出
        atx.send(vec![0; 6400]).unwrap();
        assert_eq!(
            bridge_pump(&arx, &tx, &std::sync::atomic::AtomicBool::new(false)),
            BridgeOutcome::EngineClosed
        );
    }

    /// Drained: 没有音频、也没有中止(极短录音)——桥正常退出, 不发任何东西。
    #[test]
    fn empty_recording_drains_cleanly() {
        let (atx, arx) = mpsc::channel();
        let (tx, mut rx) = ttx::unbounded_channel();
        drop(atx);
        assert_eq!(bridge_pump(&arx, &tx, &std::sync::atomic::AtomicBool::new(false)), BridgeOutcome::Drained);
        assert!(take_all(&mut rx).is_empty());
    }
}
