// 麦克风采集(Rust 移植自 Swift AudioRecorder)
// cpal tap 原生格式 → 下混 mono → 线性重采样 16k(相位推进, C10 教训: 不依赖系统重采样)
// 200ms = 6400B 分包 → std mpsc → 录音桥 → 引擎 Feed
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

const CHUNK_BYTES: usize = 6400; // 16000 * 2B * 0.2s

struct Shared {
    carry_t: f64, // 相位(输入样本单位)
    buf: Vec<u8>, // 待分包 16k PCM
    total: usize, // 累计字节(判有效音频, C15: 不能用 buf 判)
    rate: f64,
    pcm_all: Vec<u8>, // 全程累积(停止后写 WAV)
    peak: f32,        // 本次会话采集到的峰值幅度(诊断: 区分"采到静音"与"没采到")
    chunks: usize,    // 已发出的 200ms 分块数(诊断)
    /// 停采后置位: 之后到达的采集回调一律丢弃(停流与回调并发时不再写入)
    stopped: bool,
}

/// 分片发送端的共享持有(采集回调与 Recording 共用): `stop()` 把它取走即等于
/// 关闭通道——录音桥据此判定"音频已全部送达", 不依赖 cpal 流何时释放闭包。
type FeedTx = Arc<Mutex<Option<Sender<Vec<u8>>>>>;

pub struct Recording {
    /// cpal 流: stop() 取走并 drop(平台限制: 由 AppState Mutex 独占持有, 效果线程 drop)
    stream: Option<cpal::Stream>,
    shared: Arc<Mutex<Shared>>,
    feed: FeedTx,
    level: Arc<std::sync::atomic::AtomicU32>, // RMS 0-1000 定点(浮窗音量条)
    /// 会话取消令牌: 录音会话的闭包载体——B5 定时器等附属物持有它,
    /// 会话结束(停止/中止)置位, 附属物随之失效, 无全局状态
    pub cancel: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Recording {
    pub fn level_handle(&self) -> Arc<std::sync::atomic::AtomicU32> {
        self.level.clone()
    }

    pub fn total(&self) -> usize {
        self.shared.lock().unwrap().total
    }
    /// 取走全程 PCM(停止后调用)
    pub fn take_pcm(&self) -> Vec<u8> {
        std::mem::take(&mut self.shared.lock().unwrap().pcm_all)
    }
    /// 有效音频判据: 累计 >= 0.3s(9600B)
    pub fn has_enough(&self) -> bool {
        self.total() >= 9600
    }
    /// 最近 RMS 0-1000
    pub fn level(&self) -> u32 {
        self.level.load(std::sync::atomic::Ordering::Relaxed)
    }
    /// 采集诊断: (累计字节, 已发分块数, 峰值幅度)
    pub fn stats(&self) -> (usize, usize, f32) {
        let s = self.shared.lock().unwrap();
        (s.total, s.chunks, s.peak)
    }

    /// 停止采集(正常停止与取消中止共用, 差别只在残余尾音的去向):
    ///
    /// 1. 停流;
    /// 2. 标记停采——此后到达的采集回调一律丢弃;
    /// 3. `flush_tail`(正常停止): 不足一片(200ms)的残余尾音作为最后一片发出。
    ///    引擎侧"音频结束"以通道关闭为准, 残余不补发=每次松手丢最多 200ms 尾音。
    ///    取消中止时不补发(余量本来就要丢);
    /// 4. 取走分片发送端——分片通道自此关闭。录音桥把已入队的分片送完后看到
    ///    通道关闭, 自然退出; 调用方随后 join 桥线程, 即保证全部音频帧都已进
    ///    引擎通道(引擎侧的 Finish 因此严格排在它们之后)。
    ///
    /// 锁序与 ingest 一致(shared 外、feed 内): 第 2 步先在 shared 上标记, 所以
    /// 第 4 步关通道时不可能还有分片正在产出——标记前产出的分片都已入队。
    pub fn stop(&mut self, flush_tail: bool) {
        if let Some(s) = self.stream.take() {
            let _ = s.pause();
            drop(s);
        }
        let tail = {
            let mut st = self.shared.lock().unwrap();
            st.stopped = true;
            if flush_tail {
                st.take_tail()
            } else {
                st.buf.clear();
                None
            }
        };
        let mut feed = self.feed.lock().unwrap();
        if let (Some(tx), Some(tail)) = (feed.as_ref(), tail) {
            let _ = tx.send(tail);
        }
        drop(feed.take());
    }
}

impl Shared {
    /// 取走不足一片的残余(补发尾音用); 没有残余返回 None。
    fn take_tail(&mut self) -> Option<Vec<u8>> {
        if self.buf.is_empty() {
            return None;
        }
        let tail = std::mem::take(&mut self.buf);
        self.chunks += 1;
        Some(tail)
    }
}

unsafe impl Send for Recording {} // cpal Stream 平台限制; 由 AppState Mutex 独占持有, 创建线程 drop

/// (uid, name) 双元列表——uid 为 CoreAudio DeviceUID(稳定硬件 ID, 存储键), name 仅显示
pub fn list_mics() -> Vec<(String, String)> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    let mut out = vec![];
    if let Ok(devs) = host.input_devices() {
        for d in devs {
            let uid = d.id().map(|i| i.to_string()).unwrap_or_default();
            if let Ok(n) = d.description().map(|x| x.name().to_string()) {
                if !uid.is_empty() && !out.iter().any(|(u, _)| *u == uid) {
                    out.push((uid, n));
                }
            }
        }
    }
    out
}

/// 麦克风解析(存储键=CoreAudio DeviceUID 稳定硬件 ID)——从 recording.rs 归位(阶段A 第2步):
/// 设备怎么选是音频域的事, 会话域只管消费。优先级按序取第一个在线 uid;
/// 旧配置里存的名字在此迁移为 uid; 都不中回落指定设备/默认。
/// 上次命中的麦克风 uid 缓存: 按下→录音的关键路径少一次全枚举(Handy cached_device)
static MIC_CACHE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub fn resolve_mic(app: &tauri::AppHandle, cfg: &mut crate::config::Config) -> Option<String> {
    if let Some(uid) = MIC_CACHE.lock().unwrap().clone() {
        // 缓存命中: 不枚举, open 失败由 ctrl_start 的自愈重试全量重解析
        return Some(uid);
    }
    let online = list_mics();
    let mut migrated = false;
    for item in cfg.mic_priority.iter_mut() {
        if let Some((uid, _)) = online.iter().find(|(_, n)| n == item).cloned() {
            *item = uid;
            migrated = true;
        }
    }
    if !cfg.mic_device_uid.is_empty() {
        if let Some((uid, _)) = online.iter().find(|(_, n)| *n == cfg.mic_device_uid).cloned() {
            cfg.mic_device_uid = uid;
            migrated = true;
        }
    }
    if migrated {
        crate::log::elog("[mic] 旧名字配置已迁移为硬件 uid");
        let _ = crate::config::save_config(app.clone(), cfg.clone());
    }
    let picked = cfg
        .mic_priority
        .iter()
        .find(|uid| online.iter().any(|(u, _)| u == *uid))
        .cloned()
        .or_else(|| {
            if !cfg.mic_device_uid.is_empty() && online.iter().any(|(u, _)| u == &cfg.mic_device_uid) {
                Some(cfg.mic_device_uid.clone())
            } else {
                None
            }
        })
        .or_else(|| start_input_default(&online));
    if let Some(uid) = &picked {
        *MIC_CACHE.lock().unwrap() = Some(uid.clone());
    }
    picked
}

/// 设备失效时清缓存(自愈重试路径调用)
pub fn invalidate_mic_cache() {
    *MIC_CACHE.lock().unwrap() = None;
}

fn start_input_default(online: &[(String, String)]) -> Option<String> {
    use cpal::traits::{DeviceTrait, HostTrait};
    if let Some(d) = cpal::default_host().default_input_device() {
        if let Ok(uid) = d.id() {
            let u = uid.to_string();
            if online.iter().any(|(x, _)| *x == u) {
                return Some(u);
            }
        }
    }
    online.first().map(|(u, _)| u.clone())
}

pub fn start_input(device: Option<String>, tx: Sender<Vec<u8>>) -> Result<Recording, String> {
    let host = cpal::default_host();
    // device 语义 = CoreAudio DeviceUID(稳定硬件 ID); 找不到时回落默认设备
    let dev = match &device {
        Some(uid) if !uid.is_empty() => {
            let found = host
                .input_devices()
                .map_err(|e| e.to_string())?
                .find(|d| d.id().ok().map(|i| i.to_string()).as_deref() == Some(uid.as_str()));
            match found {
                Some(d) => d,
                None => host.default_input_device().ok_or("没有默认输入设备")?,
            }
        }
        _ => host.default_input_device().ok_or("没有默认输入设备")?,
    };
    let cfg = dev.default_input_config().map_err(|e| e.to_string())?;
    let rate = cfg.sample_rate() as f64;
    let channels = cfg.channels() as usize;
    let fmt = cfg.sample_format();
    let dev_name = dev
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "?".into());
    crate::log::elog(&format!(
        "[audio] 打开设备 name={dev_name} requested_uid={:?} rate={rate} ch={channels} fmt={fmt:?}",
        device
    ));

    let shared = Arc::new(Mutex::new(Shared {
        carry_t: 0.0,
        buf: vec![],
        total: 0,
        rate,
        pcm_all: vec![],
        peak: 0.0,
        chunks: 0,
        stopped: false,
    }));
    let feed: FeedTx = Arc::new(Mutex::new(Some(tx)));
    let level = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let lv2 = level.clone();
    let sh2 = shared.clone();
    let fd2 = feed.clone();
    // 诊断: 流错误必须进 app.log(此前只有 eprintln, 打包版不可见)
    let err_fn = |e| {
        crate::log::elog(&format!("[audio] stream error: {e}"));
    };

    let stream = match fmt {
        cpal::SampleFormat::F32 => dev.build_input_stream(
            cfg.clone().into(),
            move |data: &[f32], _| {
                update_level(&lv2, data);
                ingest(data, channels, &sh2, &fd2)
            },
            err_fn,
            None,
        ),
        cpal::SampleFormat::I16 => {
            let sh3 = shared.clone();
            let fd3 = feed.clone();
            let lv3 = level.clone();
            dev.build_input_stream(
                cfg.clone().into(),
                move |data: &[i16], _| {
                    let f: Vec<f32> = data.iter().map(|x| *x as f32 / 32768.0).collect();
                    update_level(&lv3, &f);
                    ingest(&f, channels, &sh3, &fd3)
                },
                err_fn,
                None,
            )
        }
        other => return Err(format!("不支持的采样格式: {other:?}")),
    }
    .map_err(|e| e.to_string())?;

    stream.play().map_err(|e| e.to_string())?;
    Ok(Recording {
        stream: Some(stream),
        shared,
        feed,
        level,
        cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    })
}

/// 下混任意声道到 mono
fn downmix(data: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return data.to_vec();
    }
    data.chunks(channels)
        .map(|c| c.iter().sum::<f32>() / channels as f32)
        .collect()
}

/// 线性重采样 mono→16k i16le(照 Swift: 相位推进, 边界不跨缓冲插值)
/// 返回 (pcm字节, 新相位)——纯函数可测
fn resample_to_16k(mono: &[f32], src_rate: f64, carry_t: f64) -> (Vec<u8>, f64) {
    let n = mono.len();
    let ratio = src_rate / 16000.0;
    let mut t = carry_t;
    let mut out = Vec::new();
    while t + 1.0 < n as f64 {
        let i0 = t as usize;
        let f = (t - i0 as f64) as f32;
        let v = mono[i0] * (1.0 - f) + mono[i0 + 1] * f;
        let v = (v.clamp(-1.0, 1.0) * 32767.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
        t += ratio;
    }
    (out, (t - n as f64).max(0.0))
}

fn ingest(data: &[f32], channels: usize, s: &Arc<Mutex<Shared>>, feed: &FeedTx) {
    let mut st = s.lock().unwrap();
    if st.stopped {
        return; // 已停采: 停流与回调并发时的迟到数据, 丢弃
    }
    let mono = downmix(data, channels);
    if mono.is_empty() {
        return;
    }
    // 诊断: 峰值(判断是否真采到声音)
    let p = mono.iter().fold(0.0f32, |a, &v| a.max(v.abs()));
    if p > st.peak {
        st.peak = p;
    }
    let (pcm, carry) = resample_to_16k(&mono, st.rate, st.carry_t);
    st.carry_t = carry;
    let produced = pcm.len();
    // C15: total = 累计产出字节(含已发分块), 不能用 buf.len() 判
    st.total += produced;
    st.buf.extend_from_slice(&pcm);
    st.pcm_all.extend_from_slice(&pcm);
    // 200ms 分包。锁序 shared(外)→feed(内), 与 stop() 一致。
    // 发送端在 stop() 里才被取走, 而那里先在 shared 上标记了 stopped——
    // 所以走到这里的分片, 其发送端必然还在。
    while st.buf.len() >= CHUNK_BYTES {
        let piece: Vec<u8> = st.buf.drain(..CHUNK_BYTES).collect();
        st.chunks += 1;
        if let Some(tx) = feed.lock().unwrap().as_ref() {
            let _ = tx.send(piece);
        }
    }
}

fn update_level(lv: &std::sync::atomic::AtomicU32, data: &[f32]) {
    if data.is_empty() {
        return;
    }
    let sum: f32 = data.iter().map(|x| x * x).sum();
    let rms = (sum / data.len() as f32).sqrt();
    let v = (rms * 1000.0).clamp(0.0, 1000.0) as u32;
    lv.store(v, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
mod gap_tests {
    use super::*;

    #[test]
    fn downmix_stereo_averages() {
        let out = downmix(&[1.0, 0.0, 0.5, 0.5], 2);
        assert_eq!(out, vec![0.5, 0.5]);
    }

    #[test]
    fn downmix_mono_passthrough() {
        assert_eq!(downmix(&[0.1, 0.2], 1), vec![0.1, 0.2]);
    }

    #[test]
    fn resample_48k_ratio_output_count() {
        // 480 个 48k 样本 = 10ms → 应产出 ~160 个 16k 样本 = ~320 字节
        let mono: Vec<f32> = (0..480).map(|i| ((i as f32) * 0.01).sin()).collect();
        let (pcm, carry) = resample_to_16k(&mono, 48000.0, 0.0);
        assert_eq!(pcm.len() / 2, 160, "48k→16k 1/3 采样数");
        assert!(carry < 3.0, "相位残留小");
    }

    #[test]
    fn resample_carry_continuity_no_double_count() {
        // 两段连续喂入: 总产出 = 单段长输入产出(±1 样本), 边界不重复不丢失
        let mono: Vec<f32> = (0..960).map(|i| ((i as f32) * 0.02).sin()).collect();
        let (a, carry) = resample_to_16k(&mono[..480], 48000.0, 0.0);
        let (b, _) = resample_to_16k(&mono[480..], 48000.0, carry);
        let (whole, _) = resample_to_16k(&mono, 48000.0, 0.0);
        assert!(((a.len() + b.len()) as i64 - whole.len() as i64).abs() <= 2, "分块与整段产出一致");
    }

    #[test]
    fn resample_amplitude_clamped() {
        let mono = vec![10.0f32, -10.0, 10.0, -10.0];
        let (pcm, _) = resample_to_16k(&mono, 16000.0, 0.0);
        for i in 0..pcm.len() / 2 {
            let v = i16::from_le_bytes([pcm[i * 2], pcm[i * 2 + 1]]);
            assert_eq!(v.abs(), i16::MAX, "超幅样本应被钳到满幅");
        }
    }

    #[test]
    fn resample_short_input_no_panic() {
        let (pcm, _) = resample_to_16k(&[0.5], 48000.0, 0.0);
        assert!(pcm.is_empty(), "单样本不足以插值");
    }

    fn shared() -> Arc<Mutex<Shared>> {
        Arc::new(Mutex::new(Shared {
            carry_t: 0.0,
            buf: vec![],
            total: 0,
            rate: 16000.0,
            pcm_all: vec![],
            peak: 0.0,
            chunks: 0,
            stopped: false,
        }))
    }

    fn feed_channel() -> (FeedTx, std::sync::mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (Arc::new(Mutex::new(Some(tx))), rx)
    }

    /// 采集分片 + 残余尾音: 满 200ms 出片, 不足的留在 buf 由 take_tail 取走——
    /// 两步合起来音频一字节不丢(正常停止时 stop(true) 把尾音作为最后一片补发;
    /// 以前残余从不发出, 引擎每次都少最后最多 200ms)。
    #[test]
    fn ingest_chunks_plus_tail_lose_no_audio() {
        let (feed, rx) = feed_channel();
        let s = shared();
        ingest(&vec![0.5f32; 3200], 1, &s, &feed); // ≈6400B: 刚好/差一点到一片
        ingest(&vec![0.5f32; 2], 1, &s, &feed);
        let piece = rx.try_recv().expect("累计满 200ms 应出一片");
        assert_eq!(piece.len(), CHUNK_BYTES);
        ingest(&vec![0.5f32; 500], 1, &s, &feed); // 余下 ≈1KB: 不足一片
        assert!(rx.try_recv().is_err(), "不足一片不出片");
        let (total, tail) = {
            let mut st = s.lock().unwrap();
            let total = st.total;
            (total, st.take_tail().expect("有残余尾音"))
        };
        assert!(tail.len() > 0 && tail.len() < CHUNK_BYTES, "尾音={} 字节", tail.len());
        assert_eq!(CHUNK_BYTES + tail.len(), total, "整片 + 尾音 = 累计产出, 一字节不丢");
        assert_eq!(s.lock().unwrap().chunks, 2, "尾音片计入分块数(诊断日志对得上)");
        assert!(s.lock().unwrap().take_tail().is_none(), "残余只取一次");
        assert!(s.lock().unwrap().buf.is_empty());
    }

    /// 停采后到达的采集回调一律丢弃(停流与回调并发): 不再出片、不再累计、不写 pcm_all。
    #[test]
    fn ingest_after_stop_is_dropped() {
        let (feed, rx) = feed_channel();
        let s = shared();
        ingest(&vec![0.5f32; 3300], 1, &s, &feed);
        let before = s.lock().unwrap().total;
        s.lock().unwrap().stopped = true; // = stop() 的标记步
        ingest(&vec![0.5f32; 3300], 1, &s, &feed);
        {
            let st = s.lock().unwrap();
            assert_eq!(st.total, before, "停采后不再累计");
            assert_eq!(st.pcm_all.len(), before, "停采后不写全程音频");
        }
        assert!(rx.try_recv().is_ok(), "停采前已入队的分片仍在通道里(由录音桥照常送到引擎)");
    }
}
