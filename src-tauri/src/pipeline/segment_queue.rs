//! 分段转写队列（执行者）。段队列的**数据**住在 `core`（唯一事实源，见 `core.rs`），
//! 本模块只做三件事：入队迁移、串行执行、结果回写。
//!
//! # 为什么需要它
//!
//! 松开热键后, ASR 识别 → 词典纠错 → (可选)LLM 润色 → 交付在后台进行。
//! 此期间如果再次按下热键, 旧行为是"直接开新录音、两段并行跑完后处理":
//! - 交付顺序不保证(后一段的模型更快就先到, 听写顺序颠倒)
//! - 粘贴事务是全局单槽(paste_tx::PENDING), 且"新事务先结算旧事务"
//!   → 后一段开始粘贴时会把前一段的事务提前结算, 前一段可能只进剪贴板、
//!     没贴进光标(静默丢文本)
//! - 浮窗只有一份状态快照, 后一段的"录音中"会覆盖前一段的"转写中"
//!
//! # 规则(本轮讨论定稿, 实现与浮窗都必须遵守)
//!
//! 1. **录音独占 + 转写严格串行**: 同一时刻只有一段在录音(协调器保证);
//!    转写由本模块的单 worker 按 FIFO 逐段执行 → 交付顺序恒等于录音顺序。
//! 2. **队列不设上限**: 想录多少段就录多少段; 只有浮窗的*展示*上限(5 行)。
//! 3. **失败不阻塞**: 某段失败只标记该段(state=Failed, 保留音频与上下文),
//!    后续段照常转写、照常交付; 失败段在交付序列里空出。
//! 4. **浮窗存活**(前端按快照判定, 见 src/hud.ts):
//!    - 录音中 / 队列非空(排队或转写中) → 一直显示, 无超时
//!    - 全部交付完成 → 350ms 后收起(与既有"粘贴成功浮窗立即消失"一致)
//!    - 队列里只剩失败 → 2.5s 提示后收起(与既有"录音太短已丢弃"提示同长)
//! 5. **不丢段**: 失败段的音频与原文进历史(delivered="failed"), 可在浮窗重试或在
//!    历史页重跑; 「清空」不是丢数据——排队段的音频与原文同样先进历史
//!    (delivered="cancelled", warning="队列已清空")再出队。
//!
//! # 重试语义
//!
//! - ASR 之后的环节失败(交付/配置等): 段内已有 raw 与音频路径 → 直接重新入队,
//!   只重跑后处理(不重新识别, 快)。
//! - ASR 本身失败(引擎 Error, 没有 raw): 走 rerun_history 重跑识别, 其结果通过
//!   引擎事件重新入队 → 仍然按队列顺序交付。
//!   这类段的音频在入队时就落盘, 保证"能重试"不是空话。
//!
//! # 线程模型(core 化之后)
//!
//! - `enqueue*()` 由引擎事件线程调用: 只进 core 短临界区做迁移 + 版本递增。
//! - worker 是一条常驻线程: 每 100ms 醒来查 core 有无 Queued 段(无活时 CPU≈0)。
//!   旧实现的 Condvar 精准唤醒在数据搬进 core 共享锁后无法跨锁使用;
//!   定时轮询是等价替代——调度延迟 ≤100ms, 语音场景无感(转写本身以百毫秒计)。
//! - 每次状态迁移都递增 `core.version`: 轮询方(浮窗)据此感知队列变化——
//!   这是"重试/清空后浮窗不刷新"(审核 a5)的结构性修复。
//! - 浮窗状态由 `views()` 进 core 短临界区拷贝快照, 不跨线程持有锁。

use crate::core::{SegSource, SegState, SegmentEntry};

// 段投影(SegView/views/busy/has_failed/first_failed_id)已归位 core.rs:
// 数据主人出视图, 本模块只留写侧(入队/出队/状态推进)。消费方从 core 读。

/// worker 单段执行结果(内部): 失败时携带纠正稿与 llm_used, 留痕不降级
enum WorkOutcome {
    Done,
    Failed { reason: String, final_text: String, llm_used: bool },
}

/// 启动 worker 线程(在 lib.rs setup 调用一次)
pub fn start(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        // 1) 取一段: FIFO——最早的 Queued(重试回队的段也按它在队列里的位置参与排序)
        let run = {
            let mut c = crate::core::lock();
            match c.queue.items.iter().position(|s| s.state == SegState::Queued) {
                Some(pos) => {
                    let s = &mut c.queue.items[pos];
                    s.state = SegState::Settling; // 结算中(Transcribing 已被"引擎在途"占用, 五态分工)
                    let taken = (s.id, s.raw.clone(), s.ho.clone(), s.asr_failed);
                    c.version += 1;
                    taken
                }
                None => {
                    drop(c);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    continue;
                }
            }
        };
        let (id, raw, ho, asr_failed) = run;

        // 2) 执行(不持锁): ASR 阶段失败过的段不再跑后处理, 直接判失败
        let outcome = if asr_failed {
            WorkOutcome::Failed { reason: "语音识别失败".to_string(), final_text: String::new(), llm_used: false }
        } else {
            match crate::pipeline::post_process(app.clone(), raw.clone(), ho.clone()) {
                crate::pipeline::Outcome::Delivered | crate::pipeline::Outcome::NoSpeech => WorkOutcome::Done,
                crate::pipeline::Outcome::Failed { reason, final_text, llm_used } => {
                    WorkOutcome::Failed { reason, final_text, llm_used }
                }
            }
        };

        // 3) 回写: 成功出队; 失败保留(可重试), 并把音频与原文补进历史(不丢段)。
        //    失败留痕由这里统一写(pipeline 交付失败不再自写历史——修双写, 审核a-6)
        let mut fail_record: Option<(String, String, bool, crate::pipeline::SessionHandoff, String)> = None;
        {
            let mut c = crate::core::lock();
            if let Some(pos) = c.queue.items.iter().position(|s| s.id == id) {
                match outcome {
                    WorkOutcome::Done => {
                        c.queue.items.remove(pos);
                        c.version += 1;
                    }
                    WorkOutcome::Failed { reason, final_text, llm_used } => {
                        let s = &mut c.queue.items[pos];
                        s.state = SegState::Failed;
                        s.reason = Some(reason.clone());
                        // ASR 阶段失败的段在入队时已经落盘+写过历史, 这里只处理后处理失败
                        if !s.asr_failed {
                            fail_record = Some((s.raw.clone(), final_text, llm_used, s.ho.clone(), reason));
                        }
                        c.version += 1;
                    }
                }
            }
        }
        if let Some((raw, final_text, llm_used, ho, reason)) = fail_record {
            let p = record_failed(&app, &raw, &final_text, llm_used, &ho, &reason);
            log_debug(&format!("后处理失败已入历史 audio={:?}", p));
        }
        // R2+批4: Esc 收窗不再由 pipeline 反调 capture——监听线程自查 core
        // (busy/recording 归静后 200ms 内自关), 见 capture/key.rs esc_listen_begin
        log_debug("队列状态变化");
    });
}

/// 引擎 Result 到达(段推进: Transcribing→Queued, raw 落段)。
/// 段 spawn 即建(2026-11-06): 不再创建新段, 找到本段(gen)推进并把交接
/// 上下文(ho)整体落到段上(ctrl_stop 之前 ho 只在交接箱里)。
/// 门面名 submit_live 表达意图"提交一段转写"。
pub fn submit_live(_app: &tauri::AppHandle, raw: String, ho: Option<crate::pipeline::SessionHandoff>) -> u64 {
    let ho = ho.unwrap_or_default();
    let gen = ho.gen;
    let mut c = crate::core::lock();
    // 段不在(自测构造/极端时序): 兜底建段, 保证"结果必成段"
    let id = match c.queue.items.iter_mut().find(|s| s.ho.gen == gen && s.source == SegSource::Live && s.state == SegState::Transcribing) {
        Some(s) => {
            s.state = SegState::Queued;
            s.raw = raw;
            s.partial.clear();
            s.ho = ho;
            s.id
        }
        None => {
            let id = c.queue.next_id;
            c.queue.next_id += 1;
            c.queue.items.push_back(SegmentEntry {
                id,
                source: SegSource::Live,
                rerun_ts: None,
                partial: String::new(),
                raw,
                ho,
                state: SegState::Queued,
                reason: None,
                asr_failed: false,
            });
            id
        }
    };
    c.version += 1;
    drop(c);
    log_debug("入队");
    id
}

/// Rerun 任务入队(历史页"重转"): 状态直接 Transcribing——它自带引擎会话
/// (重放喂入), 不经 worker 调度(worker 只取 Queued, 天然跳过); 结算由
/// rerun 事件桥完成(词典→LLM→回写条目)后出队。入队=登记"这个重转在途",
/// 让 core 投影(HUD/主窗)能看到它。
pub fn submit_rerun(ts: &str, ho: crate::pipeline::SessionHandoff) -> u64 {
    let mut c = crate::core::lock();
    let id = c.queue.next_id;
    c.queue.next_id += 1;
    c.queue.items.push_back(SegmentEntry {
        id,
        source: SegSource::Rerun,
        rerun_ts: Some(ts.to_string()),
        partial: String::new(),
        raw: String::new(),
        ho,
        state: SegState::Transcribing,
        reason: None,
        asr_failed: false,
    });
    c.version += 1;
    drop(c);
    log_debug("重转任务入队");
    id
}

/// Rerun 任务出队(结算完成/失败时由 rerun 桥调用)
pub fn finish_rerun(id: u64) {
    let mut c = crate::core::lock();
    c.queue.items.retain(|s| s.id != id);
    c.version += 1;
}

/// 提交一段 ASR 失败的段(引擎 Error 事件调用; 松手时才发现引擎已死也走这里)。
///
/// 失败留痕的**唯一闭环**(2026-12-13)——"不丢段"从此覆盖到录音中途:
/// - **录音中途失败**(`ho == None`: 交接箱还没写, 段仍在 Recording): 此刻音频还在录,
///   落盘与写历史都为时过早(不完整)。只把原因记在段上并标记 ASR 已失败, 段留在
///   Recording 等松手; ctrl_stop 收尾时带着完整音频再调本函数。
///   (旧行为: 用一份空交接当场写一条无音频的历史并另建一个失败段, 原段永远卡在
///   Recording; 松手时完整的音频随 Finish 发送失败被扔掉——99.9s 录音蒸发。)
/// - **音频已完整**(`ho == Some`): 落盘 WAV + 写一条失败历史(delivered="failed") +
///   段推进 Failed 留在队列里等重试(带音频路径)。失败原因优先取引擎中途死亡时记在
///   段上的那条(比松手时的默认文案准确)。
/// - **本段已是 Failed**: 不重复留痕(松手后引擎才报错, 或同一失败被报了两次)。
/// - **找不到本段**(自测通道 gen=0 / 失败段重试的重放): 兜底新建失败段。
///
/// worker 不会重跑 ASR 失败段的后处理(asr_failed=true), 它在队列里只等重试/关闭。
pub fn submit_failed(
    app: &tauri::AppHandle,
    reason: String,
    ho: Option<crate::pipeline::SessionHandoff>,
    gen: u64,
) -> u64 {
    submit_failed_with(reason, ho, gen, |ho, why| record_failed(app, "", "", false, ho, why))
}

/// submit_failed 的决策(纯状态迁移, 不碰磁盘)
enum FailPlan {
    /// 无事可做: 段上已留痕(录音中途失败只记原因)或已是 Failed(不重复写历史)
    Settled(u64),
    /// 落盘 + 写历史。`id` = 认领留痕的那个段: 锁内已把它切成 Failed(Some), 或找不到
    /// 本段、留痕后兜底新建(None)
    Record { id: Option<u64>, ho: crate::pipeline::SessionHandoff, reason: String },
}

/// submit_failed 的内核: 状态迁移在 core 锁内完成, 磁盘 IO(`record`)在锁外执行——
/// 单测注入假的 record 即可验证留痕时机与次数。
///
/// "认领"发生在锁内: 决定留痕的那次调用在放锁之前就把段切成 Failed。磁盘 IO 期间
/// 若同 gen 的失败再报上来(引擎线程与 ctrl_stop 先后脚进入、重复事件), 后到的在
/// 锁内看到 Failed 直接返回——不会写出第二份 WAV 和第二条历史。
pub(crate) fn submit_failed_with(
    reason: String,
    ho: Option<crate::pipeline::SessionHandoff>,
    gen: u64,
    record: impl FnOnce(&crate::pipeline::SessionHandoff, &str) -> Option<String>,
) -> u64 {
    let mid_recording;
    let plan = {
        let mut c = crate::core::lock();
        let pos = if gen == 0 {
            None
        } else {
            c.queue.items.iter().position(|s| s.ho.gen == gen && s.source == SegSource::Live)
        };
        // (克隆一份进 match: 各分支绑定的是副本, 兜底分支仍能取走原值)
        match (ho.clone(), pos) {
            // 录音中途引擎死亡: 只留痕
            (None, Some(p)) if c.queue.items[p].state == SegState::Recording => {
                let s = &mut c.queue.items[p];
                let id = s.id;
                if s.reason.is_none() {
                    s.reason = Some(reason); // 第一次报的原因为准
                }
                s.asr_failed = true;
                c.version += 1;
                mid_recording = true;
                FailPlan::Settled(id)
            }
            // 音频完整 + 本段在途(还在录/松手后引擎在途): 锁内先认领(切成 Failed),
            // 落盘与写历史在锁外做, 做完再回填音频路径
            (Some(ho), Some(p)) if matches!(c.queue.items[p].state, SegState::Recording | SegState::Transcribing) => {
                mid_recording = false;
                let s = &mut c.queue.items[p];
                let id = s.id;
                let why = s.reason.take().unwrap_or(reason);
                s.state = SegState::Failed;
                s.reason = Some(why.clone());
                s.asr_failed = true;
                s.partial.clear();
                s.ho = ho.clone();
                c.version += 1;
                FailPlan::Record { id: Some(id), ho, reason: why }
            }
            // 已留痕/已被别人认领: 不重复
            (_, Some(p)) if c.queue.items[p].state == SegState::Failed => {
                mid_recording = false;
                FailPlan::Settled(c.queue.items[p].id)
            }
            // 找不到本段: 兜底
            _ => {
                mid_recording = false;
                FailPlan::Record { id: None, ho: ho.unwrap_or_default(), reason }
            }
        }
    };
    match plan {
        FailPlan::Settled(id) => {
            if mid_recording {
                log_debug("ASR 失败(录音中途): 段留痕, 等松手带完整音频收尾");
            }
            id
        }
        FailPlan::Record { id, mut ho, reason } => {
            let audio = record(&ho, &reason); // 磁盘 IO, 不占 core 锁
            ho.audio_path = audio;
            let mut c = crate::core::lock();
            let id = match id.and_then(|id| c.queue.items.iter().position(|s| s.id == id)) {
                Some(p) => {
                    // 段在锁内已是 Failed: 这里只回填落盘后的音频路径(重试要读它)
                    let s = &mut c.queue.items[p];
                    s.ho.audio_path = ho.audio_path;
                    s.id
                }
                None => {
                    let id = c.queue.next_id;
                    c.queue.next_id += 1;
                    c.queue.items.push_back(SegmentEntry {
                        id,
                        source: SegSource::Live,
                        rerun_ts: None,
                        partial: String::new(),
                        raw: String::new(),
                        ho,
                        state: SegState::Failed,
                        reason: Some(reason),
                        asr_failed: true,
                    });
                    id
                }
            };
            c.version += 1;
            drop(c);
            log_debug("ASR 失败段推进(已落盘+入历史)");
            id
        }
    }
}

/// 失败留痕(唯一的历史失败写入点): 音频落盘 + 历史记录(delivered="failed")。
/// 返回落盘后的音频路径。final_text/llm_used 来自失败时已产出的纠正结果(不降级)。
///
/// 规则 5 的落点: 无论失败发生在 ASR 阶段还是后处理阶段, 音频与原文都必须能再找到。
fn record_failed(
    app: &tauri::AppHandle,
    raw: &str,
    final_text: &str,
    llm_used: bool,
    ho: &crate::pipeline::SessionHandoff,
    reason: &str,
) -> Option<String> {
    use tauri::Manager;
    let mut audio = ho.audio_path.clone();
    if !ho.pcm.is_empty() {
        if let Some(p) = crate::pipeline::history::save_wav(app, &ho.pcm) {
            app.state::<std::sync::Mutex<crate::AppState>>().lock().unwrap().last_audio = Some(p.clone());
            audio = Some(p);
        }
    }
    let keep = crate::config::get_config(app.clone()).map(|c| c.keep_audio_count.max(1) as usize).unwrap_or(20);
    crate::pipeline::history::prune_recordings(app, keep);
    let rec = crate::pipeline::history::HistoryRecord {
        ts: crate::pipeline::now_local_pub(),
        engine: ho.engine.clone(),
        raw: raw.to_string(),
        final_text: final_text.to_string(),
        llm_used,
        delivered: "failed".into(),
        audio_path: audio.clone().unwrap_or_default(),
        warning: Some(reason.to_string()),
        duration_ms: ho.duration_ms,
        llm_thinking: None,
        screenshot: None,
    };
    crate::pipeline::history::append(app, &rec);
    audio
}

/// 空转写留痕(没听清/全程没声音): 只写一条历史(delivered="none"), 不进队列、不留常驻状态。
///
/// 与 record_failed 的唯一区别是 `delivered` 值: "none" = 本来就没有内容可交付, 不是失败。
/// 旧实现(1cbc9d8^ 的 engines.rs:85 Error 分支)就是这个语义, 队列化时误把它并入失败路径(issue #6)。
pub fn record_no_speech(
    app: &tauri::AppHandle,
    ho: Option<crate::pipeline::SessionHandoff>,
    msg: &str,
) -> Option<String> {
    use tauri::Manager;
    let ho = ho.unwrap_or_default();
    crate::core::segment_discard(ho.gen); // 段删除(没听清不进失败队列, 无常驻状态)
    let mut audio = ho.audio_path.clone();
    if !ho.pcm.is_empty() {
        if let Some(p) = crate::pipeline::history::save_wav(app, &ho.pcm) {
            app.state::<std::sync::Mutex<crate::AppState>>().lock().unwrap().last_audio = Some(p.clone());
            audio = Some(p);
        }
    }
    let keep = crate::config::get_config(app.clone()).map(|c| c.keep_audio_count.max(1) as usize).unwrap_or(20);
    crate::pipeline::history::prune_recordings(app, keep);
    let rec = crate::pipeline::history::HistoryRecord {
        ts: crate::pipeline::now_local_pub(),
        engine: ho.engine.clone(),
        raw: String::new(),
        final_text: String::new(),
        llm_used: false,
        delivered: "none".into(),
        audio_path: audio.clone().unwrap_or_default(),
        warning: Some(msg.to_string()),
        duration_ms: ho.duration_ms,
        llm_thinking: None,
        screenshot: None,
    };
    crate::pipeline::history::append(app, &rec);
    log_debug("空转写已入历史(不进队列)");
    // R2+批4: NoSpeech 也是段终态(不进队列)——Esc 收窗由监听线程自查 core, 此处不再反调
    audio
}

/// 重试一段失败(浮窗按钮/历史页调用)
pub fn retry(app: &tauri::AppHandle, id: u64) -> Result<(), String> {
    let (path, asr_failed) = {
        let mut c = crate::core::lock();
        let pos = c.queue.items.iter().position(|s| s.id == id).ok_or("该段已不在队列中")?;
        if c.queue.items[pos].state != SegState::Failed {
            return Err("该段不是在失败状态".into());
        }
        if c.queue.items[pos].asr_failed {
            // ASR 阶段失败 → 重跑识别(rerun_history 读已落盘 WAV); 结果会作为新段重新入队
            (c.queue.items[pos].ho.audio_path.clone().unwrap_or_default(), true)
        } else {
            c.queue.items[pos].state = SegState::Queued;
            c.queue.items[pos].reason = None;
            c.version += 1;
            (String::new(), false)
        }
    };
    if asr_failed {
        if path.is_empty() {
            return Err("该段没有可用的音频文件".into());
        }
        remove(id);
        crate::commands::replay_for_delivery(app.clone(), path)?;
    }
    log_debug("重试");
    Ok(())
}

/// 清空队列(浮窗「清空」按钮, 前端两步确认后调用)
///
/// 语义: 不转写 ≠ 丢数据 —— 排队中的段先把音频与原文写进历史
/// (delivered="cancelled", warning="队列已清空"), 再出队;
/// 正在转写的那一段不受影响(它已经跑起来了, 让它交付完)。
pub fn clear(app: &tauri::AppHandle) -> usize {
    // 出队 + 备份要清掉的段(段是不可 Clone 的持有权对象, 逐个搬运)
    let dropped: Vec<SegmentEntry> = {
        let mut c = crate::core::lock();
        let mut keep = std::collections::VecDeque::new();
        let mut dropped: Vec<SegmentEntry> = Vec::new();
        while let Some(s) = c.queue.items.pop_front() {
            if s.state == SegState::Queued {
                dropped.push(s);
            } else {
                keep.push_back(s);
            }
        }
        c.queue.items = keep;
        if !dropped.is_empty() {
            c.version += 1;
        }
        dropped
    };
    let n = dropped.len();
    for s in dropped {
        if !s.ho.pcm.is_empty() {
            let _ = crate::pipeline::history::save_wav(app, &s.ho.pcm);
        }
        let rec = crate::pipeline::history::HistoryRecord {
            ts: crate::pipeline::now_local_pub(),
            engine: s.ho.engine.clone(),
            raw: s.raw.clone(),
            final_text: s.raw.clone(),
            llm_used: false,
            delivered: "cancelled".into(),
            audio_path: s.ho.audio_path.clone().unwrap_or_default(),
            warning: Some("队列已清空".into()),
            duration_ms: s.ho.duration_ms,
            llm_thinking: None,
            screenshot: None,
        };
        crate::pipeline::history::append(app, &rec);
    }
    log_debug("清空队列");
    n
}

/// 「关闭」: 不再提示队列里的失败段(浮窗按钮)。
///
/// 语义 = 只停止提示, 不丢数据 —— 失败段的音频与原文在失败当时就已写进历史
/// (`delivered="failed"`), 之后仍可在主窗「历史」里重跑。
/// 已交付/正在转写的段不受影响。
pub fn dismiss_failed() -> usize {
    let n = {
        let mut c = crate::core::lock();
        let before = c.queue.items.len();
        c.queue.items.retain(|s| s.state != SegState::Failed);
        let removed = before - c.queue.items.len();
        if removed > 0 {
            c.version += 1;
        }
        removed
    };
    log_debug("失败段已关闭提示");
    n
}

// 段投影已归位 core.rs(views/busy/has_failed/first_failed_id/SegView):
// 数据主人出视图, 本模块只留写侧(入队/出队/状态推进)。消费方从 core 读。

/// 出队一段(重试用; ASR 重跑前把原段移掉)
fn remove(id: u64) {
    let mut c = crate::core::lock();
    if let Some(pos) = c.queue.items.iter().position(|s| s.id == id) {
        c.queue.items.remove(pos);
        c.version += 1;
    }
}

/// 测试辅助: 队列长度/段 id 列表(单测用, 不参与运行时逻辑)
#[cfg(test)]
pub fn debug_ids() -> Vec<(u64, SegState)> {
    let c = crate::core::lock();
    c.queue.items.iter().map(|s| (s.id, s.state)).collect()
}

#[cfg(test)]
pub fn debug_reset() {
    let mut c = crate::core::lock();
    c.queue.items.clear();
    c.queue.next_id = 1;
}

#[cfg(test)]
fn debug_push(id: u64, state: SegState) {
    let mut c = crate::core::lock();
    c.queue.items.push_back(SegmentEntry {
        id,
        source: SegSource::Live,
        rerun_ts: None,
        partial: String::new(),
        raw: format!("seg{id}"),
        ho: Default::default(),
        state,
        reason: None,
        asr_failed: false,
    });
    c.version += 1;
}

fn log_debug(what: &str) {
    let (queued, trans, failed) = {
        let c = crate::core::lock();
        (
            c.queue.items.iter().filter(|s| s.state == SegState::Queued).count(),
            c.queue.items.iter().filter(|s| s.state == SegState::Transcribing).count(),
            c.queue.items.iter().filter(|s| s.state == SegState::Failed).count(),
        )
    };
    crate::log::elog(&format!("[queue] {what}: queued={queued} transcribing={trans} failed={failed}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 队列域测试互斥: 多个测试并行操作同一个 core.queue(push/reset 竞争),
    /// 不加锁会在并发窗口下互相清空——曾因新增测试改变调度时序而暴露
    fn queue_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::core::TEST_SESSION_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn fifo_order_and_states() {
        let _g = queue_guard();
        debug_reset();
        for id in 1..=3u64 {
            debug_push(id, SegState::Queued);
        }
        let ids = debug_ids();
        assert_eq!(ids, vec![(1, SegState::Queued), (2, SegState::Queued), (3, SegState::Queued)]);
        // 取最早的一个 → Transcribing
        {
            let mut c = crate::core::lock();
            let pos = c.queue.items.iter().position(|s| s.state == SegState::Queued).unwrap();
            c.queue.items[pos].state = SegState::Transcribing;
            c.version += 1;
        }
        let ids = debug_ids();
        assert_eq!(ids, vec![(1, SegState::Transcribing), (2, SegState::Queued), (3, SegState::Queued)]);
        // busy/has_failed 的判定
        assert!(crate::core::busy() && !crate::core::has_failed());
        debug_reset();
        assert!(!crate::core::busy() && !crate::core::has_failed());
    }

    #[test]
    fn failed_segment_keeps_position_and_does_not_block() {
        let _g = queue_guard();
        debug_reset();
        debug_push(1, SegState::Failed);
        debug_push(2, SegState::Queued);
        // 失败段留在队列里(可重试), 后面的段照常可被取走(不阻塞)
        assert!(crate::core::has_failed());
        assert_eq!(crate::core::first_failed_id(), Some(1));
        // 新投影语义: cur=最新 live 段(这里=段2, Queued), 失败段在 queue 里
        let (cur, q) = crate::core::views();
        assert_eq!(cur.as_ref().map(|c| c.text.clone()), Some("seg2".into()));
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].state, "failed");
        debug_reset();
    }

    // 队列状态迁移必须递增 core.version —— 浮窗漏刷修复的根基:
    // 轮询方(hud::poll)靠版本号变化才知道队列变了要重绘
    #[test]
    fn queue_migration_bumps_core_version() {
        let _g = queue_guard();
        debug_reset();
        let v0 = crate::core::version();
        debug_push(1, SegState::Queued);
        assert_eq!(crate::core::version(), v0 + 1);
        {
            let mut c = crate::core::lock();
            c.queue.items[0].state = SegState::Failed;
            c.version += 1;
        }
        assert_eq!(crate::core::version(), v0 + 2);
        // 纯读取不递增
        let _ = crate::core::views();
        let _ = crate::core::busy();
        assert_eq!(crate::core::version(), v0 + 2);
        debug_reset();
    }

    #[test]
    fn rerun_segment_lives_in_queue_and_projects() {
        // Rerun 任务进队列模型: 入队即 Transcribing(自带会话不经 worker),
        // 投影带 source=rerun 且不占 cur 位(cur 是 Live 专用); 出队即消失
        let _g = queue_guard();
        debug_reset();
        crate::core::lock().queue.items.push_back(SegmentEntry {
            id: 100,
            source: SegSource::Rerun,
            rerun_ts: Some("ts-x".into()),
            partial: String::new(),
            raw: String::new(),
            ho: Default::default(),
            state: SegState::Transcribing,
            reason: None,
            asr_failed: false,
        });
        crate::core::lock().version += 1;
        // 2026-11-06 新语义: rerun 是后台任务, 不算"语音链路忙"(不影响浮窗收窗,
        // 用户定则"配置页的重新转换不算到这"), 投影整体滤掉(展示端不知道 rerun)
        assert!(!crate::core::busy(), "Rerun 段不算语音链路在途");
        let (cur, q) = crate::core::views();
        assert!(cur.is_none(), "Rerun 段不进投影");
        assert_eq!(q.len(), 0, "Rerun 段不进投影");
        assert_eq!(crate::core::rerun_active(), vec!["ts-x".to_string()], "进行中重转=队列投影(rerun_active 专用)");
        finish_rerun(100);
        assert!(!crate::core::busy());
        assert!(crate::core::rerun_active().is_empty(), "出队即从投影消失");
        debug_reset();
    }

    /// 段的状态与音频路径(断言用)
    fn seg(id: u64) -> (SegState, Option<String>, bool, Option<String>, String) {
        let c = crate::core::lock();
        let s = c.queue.items.iter().find(|s| s.id == id).expect("段应在队列里");
        (s.state, s.reason.clone(), s.asr_failed, s.ho.audio_path.clone(), s.partial.clone())
    }

    fn handoff_with(gen: u64, secs: usize) -> crate::pipeline::SessionHandoff {
        crate::pipeline::SessionHandoff {
            audio_path: None,
            pcm: std::sync::Arc::new(vec![0u8; 32000 * secs]),
            duration_ms: (secs * 1000) as u64,
            engine: "native".into(),
            gen,
            ..Default::default()
        }
    }

    /// 2026-12-13 真机(上一条没算完时按下 → model busy → 99.9s 录音蒸发)的回归金标:
    /// 引擎在录音中途死亡 → 松手时完整音频必落盘、只写一条失败历史、段转 Failed。
    #[test]
    fn engine_dies_mid_recording_then_release_keeps_audio_with_single_record() {
        let _g = queue_guard();
        debug_reset();
        crate::core::open_live_segment(7); // 按下
        crate::core::segment_stream(7, "已经说出来的字");
        // 引擎中途报错: 交接箱未写(ho=None), 段还在 Recording——只留痕, 绝不现在落盘
        let id = submit_failed_with("流式会话开启失败: model busy".into(), None, 7, |_, _| {
            panic!("录音还没结束, 不应落盘写历史")
        });
        assert_eq!(seg(id).0, SegState::Recording, "录音仍在进行, 段保持 Recording");
        assert_eq!(seg(id).1.as_deref(), Some("流式会话开启失败: model busy"), "死因记在段上");
        assert!(seg(id).2, "ASR 已失败");
        assert_eq!(seg(id).4, "已经说出来的字", "录音中回显不闪断");
        assert!(crate::core::engine_pending(), "用户还按着键, 引擎段仍在途");

        // 松手: 引擎已死(Finish 发送失败), ctrl_stop 带完整音频收尾
        let calls = std::sync::Mutex::new(Vec::new());
        let id2 = submit_failed_with("引擎会话异常中断".into(), Some(handoff_with(7, 10)), 7, |ho, why| {
            calls.lock().unwrap().push((ho.pcm.len(), why.to_string(), ho.gen));
            Some("/data/recordings/rec_7.wav".into())
        });
        assert_eq!(id2, id, "同一个段, 不另建");
        assert_eq!(
            *calls.lock().unwrap(),
            vec![(320000, "流式会话开启失败: model busy".to_string(), 7)],
            "恰好留痕一次, 带完整音频, 原因取引擎自己的死因"
        );
        let (state, reason, asr_failed, audio, partial) = seg(id);
        assert_eq!(state, SegState::Failed);
        assert_eq!(reason.as_deref(), Some("流式会话开启失败: model busy"));
        assert!(asr_failed);
        assert_eq!(audio.as_deref(), Some("/data/recordings/rec_7.wav"), "失败段带音频路径, 可重试");
        assert_eq!(partial, "", "失败段清回显");
        assert_eq!(debug_ids(), vec![(id, SegState::Failed)], "队列里只有这一个段: 没有 Recording 幽灵段");
        assert!(!crate::core::engine_pending() && !crate::core::busy(), "不再有在途段");
        assert!(crate::core::has_failed());
        assert_eq!(crate::core::first_failed_id(), Some(id));

        // 重复上报(松手后引擎才报错 / 同一失败报了两次): 不再写第二条历史
        let id3 = submit_failed_with("again".into(), Some(handoff_with(7, 10)), 7, |_, _| {
            panic!("已留痕的失败段不应重复写历史")
        });
        assert_eq!(id3, id);
        assert_eq!(calls.lock().unwrap().len(), 1);
        debug_reset();
    }

    /// 对照: 松手之后才失败(交接箱已写)——当场落盘 + 写一条历史 + 段转 Failed。
    #[test]
    fn engine_fails_after_release_records_once() {
        let _g = queue_guard();
        debug_reset();
        crate::core::open_live_segment(3);
        crate::core::segment_engine_waiting(3);
        let calls = std::sync::Mutex::new(Vec::new());
        let id = submit_failed_with("连接中断".into(), Some(handoff_with(3, 4)), 3, |ho, why| {
            calls.lock().unwrap().push((ho.pcm.len(), why.to_string()));
            Some("/data/recordings/rec_3.wav".into())
        });
        assert_eq!(*calls.lock().unwrap(), vec![(128000, "连接中断".to_string())]);
        let (state, reason, asr_failed, audio, _) = seg(id);
        assert_eq!(state, SegState::Failed);
        assert_eq!(reason.as_deref(), Some("连接中断"));
        assert!(asr_failed);
        assert!(audio.is_some());
        assert_eq!(debug_ids().len(), 1);
        debug_reset();
    }

    /// 并发双写窗口: 留痕的磁盘 IO 在 core 锁外做。第一个上报正在落盘时, 同 gen 的
    /// 第二个上报(引擎线程与 ctrl_stop 先后脚、重复事件)进入——它必须在锁内看到
    /// "段已是 Failed"而直接返回: 不写第二份 WAV, 不写第二条历史, 且与第一个返回同一段。
    #[test]
    fn second_fail_report_during_disk_io_is_a_noop() {
        let _g = queue_guard();
        debug_reset();
        crate::core::open_live_segment(9);
        crate::core::segment_engine_waiting(9);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_in_io = seen.clone();
        let id = submit_failed_with("第一次上报".into(), Some(handoff_with(9, 6)), 9, move |_, why| {
            // 此刻正在"落盘"(锁已释放): 段必须已经切成 Failed
            assert_eq!(seg(1).0, SegState::Failed, "认领在锁内完成: 磁盘 IO 期间段已是 Failed");
            let seen_inner = seen_in_io.clone();
            let again = submit_failed_with("第二次上报".into(), Some(handoff_with(9, 6)), 9, |_, w| {
                seen_inner.lock().unwrap().push(format!("第二份历史:{w}"));
                Some("/data/recordings/dup.wav".into())
            });
            seen_in_io.lock().unwrap().push(format!("第二个上报返回段 {again}"));
            seen_in_io.lock().unwrap().push(format!("第一份历史:{why}"));
            Some("/data/recordings/rec_9.wav".into())
        });
        assert_eq!(
            *seen.lock().unwrap(),
            vec![format!("第二个上报返回段 {id}"), "第一份历史:第一次上报".to_string()],
            "历史只写第一份; 第二个上报不落盘不写历史"
        );
        let (state, reason, asr_failed, audio, _) = seg(id);
        assert_eq!(state, SegState::Failed);
        assert_eq!(reason.as_deref(), Some("第一次上报"));
        assert!(asr_failed);
        assert_eq!(audio.as_deref(), Some("/data/recordings/rec_9.wav"), "落盘后音频路径回填到段上");
        assert_eq!(debug_ids(), vec![(id, SegState::Failed)], "队列里只有这一个段");
        debug_reset();
    }

    /// 兜底不变: 找不到本段(失败段重试的重放 gen=0 / 自测通道)——照旧留痕并新建失败段。
    #[test]
    fn submit_failed_without_segment_still_records_new_failed_segment() {
        let _g = queue_guard();
        debug_reset();
        let calls = std::sync::Mutex::new(Vec::new());
        let ho = crate::pipeline::SessionHandoff {
            audio_path: Some("/data/recordings/retry_src.wav".into()),
            pcm: std::sync::Arc::new(Vec::new()),
            gen: 0,
            ..Default::default()
        };
        let id = submit_failed_with("重放失败".into(), Some(ho), 0, |ho, why| {
            calls.lock().unwrap().push((ho.audio_path.clone(), why.to_string()));
            None // 重放没有新音频要落盘, 沿用原 wav
        });
        assert_eq!(*calls.lock().unwrap(), vec![(Some("/data/recordings/retry_src.wav".into()), "重放失败".to_string())]);
        assert_eq!(debug_ids(), vec![(id, SegState::Failed)]);
        assert!(seg(id).2);
        debug_reset();
    }

    /// Esc 取消录音中的会话(Abort 不结算): 段必须就地删除——ctrl_abort 据此保证
    /// 不残留 Recording 幽灵段(否则 busy/engine_pending 恒真: 浮窗不收、Esc 监听不退)。
    #[test]
    fn discarded_recording_segment_leaves_no_pending_engine() {
        let _g = queue_guard();
        debug_reset();
        crate::core::open_live_segment(5);
        assert!(crate::core::busy() && crate::core::engine_pending());
        crate::core::segment_discard(5);
        assert!(!crate::core::busy() && !crate::core::engine_pending(), "取消后段不在途");
        assert!(debug_ids().is_empty());
        debug_reset();
    }
}
