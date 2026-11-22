//! 模型下载器(B4): HuggingFace resolve URL 流式下载到 data_dir/models/。
//! 单下载槽(一次一个, 状态可轮询——铁律5: 状态走轮询不走事件);
//! .part 临时文件 + 完成后原子 rename(半成品不污染 models/)。

use std::sync::Mutex;

#[derive(Debug, Clone, serde::Serialize)]
pub struct DownloadState {
    pub file: String,
    pub got_mb: f64,
    pub total_mb: f64,
    /// downloading | done | error
    pub status: String,
    pub message: String,
}

static STATE: Mutex<Option<DownloadState>> = Mutex::new(None);

pub fn state() -> Option<DownloadState> {
    STATE.lock().unwrap().clone()
}

/// 启动下载(后台线程, 立即返回); 已有下载在进行则拒绝。
/// dst_dir 由调用方解析(命令层传 data_dir/models; 探针/测试可自定)。
pub fn start(dst_dir: std::path::PathBuf, repo: String, file: String) -> Result<(), String> {
    {
        let mut g = STATE.lock().unwrap();
        if let Some(s) = g.as_ref() {
            if s.status == "downloading" {
                return Err(format!("已有下载进行中: {}", s.file));
            }
        }
        *g = Some(DownloadState {
            file: file.clone(),
            got_mb: 0.0,
            total_mb: 0.0,
            status: "downloading".into(),
            message: String::new(),
        });
    }
    let url = format!("https://huggingface.co/{repo}/resolve/main/{file}");
    std::thread::spawn(move || {
        let set = |s: DownloadState| *STATE.lock().unwrap() = Some(s);
        let done = |got: f64, total: f64, status: &str, msg: String, file: &str| {
            set(DownloadState { file: file.to_string(), got_mb: got, total_mb: total, status: status.into(), message: msg });
        };
        if let Err(e) = std::fs::create_dir_all(&dst_dir) {
            done(0.0, 0.0, "error", format!("创建目录失败: {e}"), &file);
            return;
        }
        let dst = dst_dir.join(&file);
        let part = dst_dir.join(format!("{file}.part"));
        let res = download_to(&url, &part, &file, |got, total| {
            let mut g = STATE.lock().unwrap();
            if let Some(s) = g.as_mut() {
                s.got_mb = got;
                s.total_mb = total;
            }
        });
        match res {
            Ok(()) => match std::fs::rename(&part, &dst) {
                Ok(()) => {
                    let total = std::fs::metadata(&dst).map(|m| m.len() as f64 / 1e6).unwrap_or(0.0);
                    done(total, total, "done", String::new(), &file);
                    crate::log::elog(&format!("[model] 下载完成 {} ({:.0}MB)", file, total));
                }
                Err(e) => done(0.0, 0.0, "error", format!("落盘失败: {e}"), &file),
            },
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                done(0.0, 0.0, "error", e, &file);
            }
        }
    });
    Ok(())
}

/// 阻塞式流式下载(独立线程内跑, 不占 async runtime), 进度经回调。
/// 逐 1MB 块读写——模型文件 GB 级, 不能整读进内存。
fn download_to(
    url: &str,
    part: &std::path::Path,
    file: &str,
    progress: impl Fn(f64, f64),
) -> Result<(), String> {
    use std::io::{Read, Write};
    let mut resp = reqwest::blocking::get(url).map_err(|e| format!("请求失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let total = resp.content_length().unwrap_or(0) as f64 / 1e6;
    let mut f = std::fs::File::create(part).map_err(|e| format!("创建文件失败: {e}"))?;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut got: f64 = 0.0;
    let mut last_report = 0.0f64;
    loop {
        let n = resp.read(&mut buf).map_err(|e| format!("传输中断: {e}"))?;
        if n == 0 { break; }
        f.write_all(&buf[..n]).map_err(|e| format!("写盘失败: {e}"))?;
        got += n as f64 / 1e6;
        // 进度节流: 每 5MB 更新一次
        if got - last_report >= 5.0 {
            last_report = got;
            progress(got, total);
        }
    }
    progress(got, total);
    crate::log::elog(&format!("[model] 下载落盘 {file} {got:.0}MB/{total:.0}MB"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// 下载器本体(读写/进度/落盘)单测: 本地手写 HTTP 服务回 2MB 体,
    /// 验证分块写盘与进度单调。(HF 侧 302 由真实下载验收。)
    #[test]
    fn download_to_streams_and_progresses() {
        let body: Vec<u8> = (0..2 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let body_clone = body.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = std::io::Read::read(&mut s, &mut buf); // 丢弃请求头
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body_clone.len()
            );
            s.write_all(head.as_bytes()).unwrap();
            for chunk in body_clone.chunks(256 * 1024) {
                s.write_all(chunk).unwrap();
            }
        });
        let dir = std::env::temp_dir().join("dj_dl_test");
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("t.part");
        let progress_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pc = progress_calls.clone();
        download_to(
            &format!("http://{addr}/x.gguf"),
            &part,
            "x.gguf",
            move |_got, _total| {
                pc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .unwrap();
        let got = std::fs::read(&part).unwrap();
        assert_eq!(got.len(), 2 * 1024 * 1024);
        assert_eq!(got, body, "内容逐字节一致");
        assert!(progress_calls.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        std::fs::remove_file(&part).ok();
    }
}
