//! 探针: 出字粒度 A/B——同一音频按 chunk_ms 分块流式推, 数每拍文本增长节奏。
//! 用法: cargo run --release --example stream_probe -- <model.gguf> <wav> [chunk_ms=500] [feed_ms=500]
//! 结论看输出: 每拍 display 长度序列(增长拍占比高=出字粒度细)。

use std::io::Read;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let model = args.get(1).expect("model.gguf");
    let wav = args.get(2).expect("wav 16k mono");
    let chunk_ms: i32 = args.get(3).map(|s| s.parse().unwrap()).unwrap_or(500);
    let feed_ms: i64 = args.get(4).map(|s| s.parse().unwrap()).unwrap_or(500);

    // 读 wav → f32 PCM(假定 16k mono s16; 剥 44 字节头)
    let mut raw = Vec::new();
    std::fs::File::open(&wav).unwrap().read_to_end(&mut raw).unwrap();
    let pcm: Vec<f32> = raw[44..]
        .chunks_exact(2)
        .map(|b| (i16::from_le_bytes([b[0], b[1]])) as f32 / 32768.0)
        .collect();
    println!("model={model} wav={wav} pcm={}s chunk_ms={chunk_ms} feed_ms={feed_ms}", pcm.len() / 16000);

    let m = transcribe_cpp::Model::load(std::path::Path::new(model)).expect("load");
    let mut session = m.session().expect("session");
    let run = transcribe_cpp::RunOptions { language: None, ..Default::default() };
    let opts = transcribe_cpp::StreamOptions {
        family: Some(transcribe_cpp::StreamExtension::Qwen3AsrStream(
            transcribe_cpp::Qwen3AsrStreamOptions { chunk_ms: Some(chunk_ms) },
        )),
        ..Default::default()
    };
    let mut stream = session.stream(&run, &opts).expect("stream");

    let feed_samples = (feed_ms * 16000 / 1000) as usize;
    let total = pcm.len();
    let mut pos = 0usize;
    let mut t0 = std::time::Instant::now();
    let mut grows = 0usize;
    let mut beats = 0usize;
    let mut prev = 0usize;
    let mut lens = Vec::new();
    while pos < total {
        let end = (pos + feed_samples).min(total);
        let took = std::time::Instant::now();
        stream.feed(&pcm[pos..end]).expect("feed");
        let text = stream.text().display().trim().to_string();
        let n = text.chars().count();
        lens.push(n);
        if n > prev { grows += 1; }
        prev = n;
        beats += 1;
        println!("[{:>5}ms] beat {:>2} calc={:>3}ms len={:>3} +{}", t0.elapsed().as_millis(), beats, took.elapsed().as_millis(), n, n as isize - lens.get(lens.len().saturating_sub(2)).copied().unwrap_or(n) as isize);
        pos = end;
        // 简易节拍对齐: 真实场景 tick 由 App 控制, 探针连续推即可(计算耗时即成本)
        let _ = t0;
        t0 = std::time::Instant::now();
    }
    stream.finalize().expect("finalize");
    let final_text = stream.text().display().trim().to_string();
    println!("final({}字) = {}", final_text.chars().count(), final_text);
    println!("beats={} grows={} 增长拍占比 {:.0}%", beats, grows, grows as f64 / beats as f64 * 100.0);
}
