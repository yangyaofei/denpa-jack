//! 探针: 模型下载器全链验证(B4)——真下 HF 文件到指定目录, 轮询进度到终态。
//! 用法: cargo run --release --example download_probe -- <dst_dir> [repo] [file]
//! 默认 0.6B-Q4_K_M(590MB, 最小预设)。
//! 放 examples 而非 src/bin: src/bin 的产物会被 Tauri bundle 全量打进 .app
//! (实测 rcodesign 签到了 Contents/MacOS/download_probe), examples 不进产物。

fn main() {
    let dst = std::env::args().nth(1).unwrap_or_else(|| "./tmp/probe_models".into());
    let repo = std::env::args().nth(2).unwrap_or_else(|| "handy-computer/Qwen3-ASR-0.6B-gguf".into());
    let file = std::env::args()
        .nth(3)
        .unwrap_or_else(|| "Qwen3-ASR-0.6B-Q4_K_M.gguf".into());
    println!("dst={dst} repo={repo} file={file}");
    if let Err(e) = denpa_jack_lib::model::download::start(std::path::PathBuf::from(&dst), repo, file.clone()) {
        println!("START-ERR: {e}");
        std::process::exit(1);
    }
    loop {
        std::thread::sleep(std::time::Duration::from_millis(2000));
        match denpa_jack_lib::model::download::state() {
            Some(s) => {
                println!("[{}] {} {:.0}/{:.0}MB {}", s.status, s.file, s.got_mb, s.total_mb, s.message);
                if s.status != "downloading" {
                    let ok = s.status == "done";
                    let p = std::path::Path::new(&dst).join(&file);
                    if ok {
                        let m = std::fs::metadata(&p).unwrap();
                        println!("VERIFIED {} bytes={}", p.display(), m.len());
                    } else {
                        println!("FAILED, part 文件应已清理: {}", !p.with_extension("gguf.part").exists());
                    }
                    std::process::exit(if ok { 0 } else { 2 });
                }
            }
            None => println!("[no state]"),
        }
    }
}
