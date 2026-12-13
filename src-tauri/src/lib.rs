//! Denpa Jack 后端核心（macOS 菜单栏语音输入）。
//!
//! # 架构：四域 + 基座 + 装配壳
//! - **基座**（无域归属，人人可读）：`core`（全局单锁状态中枢 + 版本计数 + 段队列与事件/通知槽）、
//!   `config`（档案制配置 + `paths`/`migrate`）、`util`（跨域纯函数）、`log`、`crash_log`
//! - **四域**（每域经 `mod.rs` 门面导出意图动词，跨域调用由 `build.rs` 门面闸强制白名单）：
//!   - `capture`（采集与感知）：`key`（handy-keys 热键与 Esc）、`recording`、`audio`/`feedback`/`mic_watch`、`screen`/`active_target`、`focus`、`permissions`
//!   - `pipeline`（流程编排）：`segment_queue`（FIFO 串行队列）、`mod`（结算总装 `post_process`）、`delivery`（AX 直写 / Cmd+V 粘贴）、`history`、`rerun`
//!   - `model`（模型能力）：`speech`（`doubao`/`zhipu`/`local` + `gateway` + `driver`）、`dict`（拼音模糊/变体/护栏）、`llm`（工具调用结构化润色）
//!   - `ui`（展示）：`hud`（浮窗状态机与事件泵）、`overlay`（NS 坐标系窗口机制）、`tray`/`tray_events`、`update`
//! - **装配壳**：`lib`（入口与 `send_ctrl`/`send_cancel`/`send_autostop` 分派）、`commands`、`autotest`、`transcription_coordinator`
//!
//! # 调用律与硬契约（详见 `build.rs` 编译期强制闸）
//! - `capture → pipeline → core` 顺流程单向；`pipeline ⇄ model` 经门面交互；`ui` 只读 `core` 投影，反向通知一律写 `core` 计数由消费方轮询。
//! - 音频链固定 16kHz mono i16le（显式小端）；交接数据经 `SessionHandoff` 流动，禁止新增会话级 `static`；
//!   AppKit UI 与系统服务 API（见 `build.rs` 主线程闸）仅允许在主线程调用。

// 基座: 状态中枢与横切关注点
pub mod core;
pub mod log;
pub mod util;
pub mod crash_log;
pub mod config;

// 四域: ui 展示 · capture 感知决策 · pipeline 流程 · model 模型
pub mod ui;
pub mod capture;
pub mod pipeline;
pub mod model;

// 装配壳: 入口+command+自测
mod commands;
mod autotest;
mod transcription_coordinator;


use tauri::Manager;

pub struct AppState {
    pub session: Option<crate::capture::recording::RecordingSession>,
    /// 最近一次已保存录音(hud 重试用)——会话产物, 归 AppState 而非全局
    pub last_audio: Option<String>,
    /// 当前引擎命令镜像(转写中 abort / 测试通道用)——会话产物
    pub engine_mirror: Option<tokio::sync::mpsc::UnboundedSender<crate::model::speech::Cmd>>,
}
impl Default for AppState {
    fn default() -> Self {
        Self { session: None, last_audio: None, engine_mirror: None }
    }
}

pub(crate) static CTRL_TX: std::sync::Mutex<Option<std::sync::mpsc::Sender<transcription_coordinator::CoordCmd>>> = std::sync::Mutex::new(None);
/// 触发模式全局缓存(save_config 同步更新; 引擎回调无 app handle 也能读; 空=hold)
pub(crate) static ACTIVATION: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// 统一入口: 全部录音触发(快捷键/托盘/前端)都发协调器信号——单一真源
pub fn send_ctrl(pressed: bool) {
    let activation = crate::ACTIVATION.lock().unwrap().clone();
    let _ = CTRL_TX.lock().unwrap().as_ref()
        .map(|tx| tx.send(transcription_coordinator::CoordCmd::Input { pressed, activation }));
}

pub fn send_cancel() {
    let _ = CTRL_TX.lock().unwrap().as_ref()
        .map(|tx| tx.send(transcription_coordinator::CoordCmd::Cancel));
}

/// B5 超长到期信号(与 send_cancel 同形: 只发信号, 决策在协调器)
pub fn send_autostop() {
    let _ = CTRL_TX.lock().unwrap().as_ref()
        .map(|tx| tx.send(transcription_coordinator::CoordCmd::AutoStopDue));
}

pub fn run() {
    let builder = tauri::Builder::default().plugin(tauri_plugin_opener::init());
    // 自测模式跳过单实例插件：单实例的判重基于应用名（不是 bundle id），
    // 会让"独立 bundle id 的测试副本"在正式实例运行时被转发参数后立刻退出，导致自测无法进行
    //（如 VOICEMAC_AUTOTEST=update 用副本验证更新链路）。
    let builder = {
        let autotest = std::env::var("VOICEMAC_AUTOTEST").is_ok();
        if autotest {
            builder
        } else {
            builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
                // 二次启动: 唤出主窗
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }))
        }
    };
    builder
        .plugin(tauri_plugin_clipboard_manager::init())
        // 内置更新：自己下载并替换自身（无 quarantine 标记，升级后保留 TCC 权限）
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .setup(|app| {
            log::log(app.handle(), "setup begin");
            app.set_activation_policy(tauri::ActivationPolicy::Accessory); // 菜单栏常驻, 不占 Dock
            // 预热数据目录缓存（history/recordings/llm_logs/app.log 都从它派生）
            log::log(app.handle(), &format!("数据目录: {}", crate::config::data_dir(app.handle()).display()));
            // 死亡诊断: 会话文件(判定上次是否正常运行结束) + 崩溃报告扫描 + 心跳
            crate::crash_log::begin_session(&crate::config::data_dir(app.handle()));
            crate::crash_log::spawn_heartbeat();
            if let Err(e) = capture::mic_watch::start() {
                log::log(app.handle(), &format!("mic_watch 注册失败: {e}"));
            }
            ui::tray_events::spawn_tray(app.handle()).map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
            // 浮窗提示事件泵(批4): capture/model/pipeline 写 core, hud 消费(100ms)
            ui::hud::start_event_pump(app.handle().clone());
            // 分段转写队列 worker: 松开热键后的后处理全部进队列串行执行
            // (规则与理由见 segment_queue.rs 顶部注释: 顺序保证 + 不丢段 + 失败不阻塞)
            pipeline::segment_queue::start(app.handle().clone());
            // 方案 B: local 引擎网关自动探活/拉起(异步, 不阻塞启动; 手动 serve 的实例直接复用)
            model::speech::gateway::prewarm(app.handle());
            // 权限总检查: 一次性查清全部必需权限(麦克风 + 辅助功能)
            // 缺项 → 落日志 + 推给前端 + 把主窗拉出来, 让用户第一眼就看到"缺什么、会怎样"
            let h = app.handle().clone();
            std::thread::spawn(move || {
                // 自测模式（VOICEMAC_AUTOTEST=*）不弹任何系统授权框：
                // 测试常常在非交互环境下跑（也可能用独立 bundle id 的副本），弹窗只会留下无人处理的气泡
                let autotest = std::env::var("VOICEMAC_AUTOTEST").is_ok();
                // 麦克风未决定 → 弹系统授权框; 已拒绝不会再弹(需去系统设置)
                if !autotest && crate::capture::permissions::mic_status_code() == 0 {
                    crate::capture::permissions::request_mic();
                    std::thread::sleep(std::time::Duration::from_millis(800));
                }
                // 辅助功能: 带引导提示的检查(AXIsProcessTrustedWithOptions(prompt))
                let ax = capture::ax_trusted(!autotest);
                let missing = crate::capture::permissions::missing();
                if missing.is_empty() {
                    log::log(&h, "[perm] 权限齐备: 麦克风 + 辅助功能");
                } else {
                    log::log(
                        &h,
                        &format!(
                            "[perm] 缺失权限 {:?} (麦克风={}, 辅助功能={})",
                            missing,
                            crate::capture::permissions::mic_status_text(),
                            ax
                        ),
                    );
                    use tauri::Emitter;
                    let _ = Emitter::emit_to(&h, "main", "permissions", &crate::capture::permissions::all());
                    crate::core::emit(crate::core::AppEvent::Notify(format!("缺少权限: {}", missing.join("、"))));
                    if let Some(w) = h.get_webview_window("main") {
                        let _ = w.show();
                        let _ = w.set_focus();
                    }
                }
            });
            // hud 浮窗
            let _hud = tauri::WebviewWindowBuilder::new(
                app,
                "hud",
                tauri::WebviewUrl::App("hud.html".into()),
            )
            .title("hud")
            .decorations(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .resizable(false)
            .visible(false)
            .transparent(true)
            .shadow(false)
            .inner_size(480.0, 200.0)
            .build()?;
            ui::overlay::position_hud_at_cursor(&app.handle().clone());
            // C55: 快捷键注册全部由 capture::key::init_shortcuts 统一完成(bindings 单一真相)
            // C13(修正版): 引擎回调只发信号到控制线程, 由它执行 start/stop/abort
            // 协调器线程(Handy 状态机) + 效果执行线程
            let (ctx, crx) = std::sync::mpsc::channel::<transcription_coordinator::CoordCmd>();
            let (fx_tx, fx_rx) = std::sync::mpsc::channel::<transcription_coordinator::Effect>();
            *CTRL_TX.lock().unwrap() = Some(ctx);
            transcription_coordinator::spawn(crx, fx_tx);
            let app_ctrl = app.handle().clone();
            std::thread::spawn(move || {
                while let Ok(effect) = fx_rx.recv() {
                    use transcription_coordinator::Effect;
                    let st = app_ctrl.state::<std::sync::Mutex<AppState>>();
                    let r = match effect {
                        Effect::Start => capture::recording::ctrl_start(app_ctrl.clone(), &st),
                        Effect::Stop => capture::recording::ctrl_stop(app_ctrl.clone(), &st),
                        Effect::Abort => capture::recording::ctrl_abort(&app_ctrl, &st),
                        Effect::CancelQueued => capture::recording::ctrl_cancel_queued(&app_ctrl),
                    };
                    if let Err(e) = &r {
                        log::log(&app_ctrl, &format!("effect {effect:?} 失败: {e}"));
                    }
                    // Start 结果回执: 失败(麦克风被拒/无Key)时协调器复位——乐观转移对账(Handy on_start_result)
                    if matches!(effect, Effect::Start) {
                        let started = matches!(&r, Ok(()));
                        let _ = CTRL_TX.lock().unwrap().as_ref()
                            .map(|tx| tx.send(transcription_coordinator::CoordCmd::StartResult { started }));
                    }
                }
            });
            // C51 多热键: 全部注册, 任一触发
            // C54 统一引擎(Handy 同构): handy-keys crate 单通道注册+触发, 无双注册
            // 自测副本不注册真热键: 避免和用户正在运行的实例抢同一组按键
            // (实测教训: 文件回放测试期间用户真实口述, 副本也收到热键, 两进程
            //  同时录音——还撞上本地网关的单流限制)
            if std::env::var("VOICEMAC_AUTOTEST").is_err() {
                capture::key::init_shortcuts(&app.handle().clone(), Box::new(send_ctrl))
                    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
            }
            // 触发模式缓存初始化(hold/toggle)
            {
                let cfg0 = config::get_config(app.handle().clone()).unwrap_or_default();
                *crate::ACTIVATION.lock().unwrap() = cfg0.activation;
            }
            // 内置引擎(native)模型预热: 后台加载 GGUF(冷启 ~4.5s), 首次按键即就绪。
            // 失败静默(会话侧重试并结算报错)——模型缺失不阻塞 App 启动
            model::native::warmup(app.handle().clone());
            log::log(app.handle(), "setup done");

            autotest::maybe_spawn(app.handle());
            Ok(())
        })
        .on_window_event(|window, event| {
            // 关窗=隐藏(菜单栏常驻); 真正退出走托盘菜单
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .manage(std::sync::Mutex::new(AppState::default()))
        .invoke_handler(tauri::generate_handler![
            commands::ping, commands::list_mics, commands::get_active_mic, commands::list_llm_models, commands::llm_selftest, commands::get_default_prompt, commands::ui_log, commands::get_history,
            commands::clear_history, commands::copy_text, commands::get_hotwords,
            commands::recording_start, commands::recording_stop,
            commands::recording_abort, commands::builtin_catalog, commands::model_download, commands::model_download_state, commands::hud_hide, commands::hud_poll, commands::poll_versions, commands::hud_resize, commands::app_version,
            commands::reveal_audio,

            commands::queue_retry, commands::queue_clear, commands::queue_dismiss,
            crate::ui::update::update_check, crate::ui::update::update_install,
            commands::open_config_file, commands::open_data_dir,
            commands::rerun_history,
            commands::local_service_status, commands::local_service_start, commands::local_service_stop,
            commands::add_binding, commands::remove_binding,
            commands::capture_begin, commands::capture_poll, commands::capture_end,
            commands::check_permissions, commands::request_microphone, commands::open_system_settings,
            commands::request_screen_permission, commands::open_screen_context_dir,
            commands::autostart_enable, commands::autostart_disable,
            config::get_config, config::save_config,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| match event {
            // 退出路径留痕: 没有这行日志时, "应用消失" 就分不清是正常退出还是崩溃
            tauri::RunEvent::ExitRequested { code, .. } => {
                log::log(app, &format!("ExitRequested code={code:?}"));
                // 收掉内置网关子进程(两段式: SIGTERM→5s→SIGKILL; 外部实例不在登记处不受影响)
                model::speech::gateway::stop();
            }
            tauri::RunEvent::Exit => {
                crate::crash_log::end_session(&crate::config::data_dir(app));
            }
            _ => {}
        });
}


