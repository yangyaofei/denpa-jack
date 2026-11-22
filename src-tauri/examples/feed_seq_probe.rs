//! 探针2: 复现 App 丢内容——按 App 实际节拍序列(不均匀块+尾部小尾巴)喂音频,
//! 对比 finalize 输出与整段转写。用法: feed_seq_probe <model> <wav> "0.4,0.6,1.0,...,0.3"
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let model = &args[1];
    let wav = &args[2];
    let seq: Vec<f64> = args[3].split(',').map(|s| s.parse().unwrap()).collect();
    let chunk_ms: i32 = args.get(4).map(|s| s.parse().unwrap()).unwrap_or(500);

    let mut raw = Vec::new();
    use std::io::Read;
    std::fs::File::open(wav).unwrap().read_to_end(&mut raw).unwrap();
    let pcm: Vec<f32> = raw[44..]
        .chunks_exact(2)
        .map(|b| (i16::from_le_bytes([b[0], b[1]])) as f32 / 32768.0)
        .collect();
    println!("pcm {:.1}s, {} 段喂入 {:?}", pcm.len() as f64 / 16000.0, seq.len(), seq);

    let m = transcribe_cpp::Model::load(std::path::Path::new(model)).unwrap();
    let mut session = m.session().unwrap();
    let run = transcribe_cpp::RunOptions {
        language: None,
        vocabulary: vec![
            "denpa".into(), "Denpa Jack".into(), "语音输入".into(), "热键".into(),
            "剪贴板".into(), "转写".into(), "润色".into(), "词典".into(), "浮窗".into(),
            "历史记录".into(), "豆包".into(), "智谱".into(), "本地引擎".into(),
        ],
        ..Default::default()
    };
    let opts = transcribe_cpp::StreamOptions {
        family: Some(transcribe_cpp::StreamExtension::Qwen3AsrStream(
            transcribe_cpp::Qwen3AsrStreamOptions { chunk_ms: Some(chunk_ms) },
        )),
        ..Default::default()
    };
    let mut stream = session.stream(&run, &opts).unwrap();
    let mut pos = 0usize;
    let mut last_len = 0usize;
    for (i, secs) in seq.iter().enumerate() {
        let n = (*secs * 16000.0) as usize;
        let end = (pos + n).min(pcm.len());
        if end == pos { break; }
        stream.feed(&pcm[pos..end]).unwrap();
        let t = stream.text().display().trim().to_string();
        println!("feed {:>2} seg={:.1}s 累计{:.1}s len={}字节", i + 1, secs, end as f64 / 16000.0, t.len());
        last_len = t.len();
        pos = end;
    }
    // 剩余全喂(模拟最后一拍 pending flush)再 finalize
    if pos < pcm.len() {
        stream.feed(&pcm[pos..]).unwrap();
        let t = stream.text().display().trim().to_string();
        println!("feed 尾巴 {:.1}s len={}字节", (pcm.len() - pos) as f64 / 16000.0, t.len());
        last_len = t.len();
    }
    let t0 = std::time::Instant::now();
    stream.finalize().unwrap();
    let fin = stream.text().display().trim().to_string();
    println!("finalize 耗时{}ms len={}字节 (finalize前 partial len={})", t0.elapsed().as_millis(), fin.len(), last_len);
    println!("final({}字) = {}", fin.chars().count(), fin);
}
