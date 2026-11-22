//! 内置引擎模型目录(B4): 预设清单(Handy 家 GGUF 量化矩阵) + 自定义
//! HuggingFace 地址解析。清单体积为 2026-11-23 HF 实测值(仅展示参考,
//! 以下载时 Content-Length 为准)。
//!
//! 量化红线(Gemini 文档交叉论证): Audio Tower 对量化敏感, <8bit 特征
//! 漂移——预设清单全部整档量化(Q4_K_M 起), 不含混合低档。

/// 目录条目: repo(HF 仓库) + file(仓库内文件名 = 本地文件名, 下载到
/// data_dir/models/ 下同名)。
#[derive(Debug, Clone, serde::Serialize)]
pub struct CatalogEntry {
    pub file: String,
    /// 展示名(如 "1.7B Q8_0")
    pub label: String,
    pub repo: String,
    pub size_mb: u64,
    pub recommended: bool,
    /// 本地 models/ 已存在(由命令层填充, 目录数据本身不含环境状态)
    pub exists: bool,
}

const REPO_06: &str = "handy-computer/Qwen3-ASR-0.6B-gguf";
const REPO_17: &str = "handy-computer/Qwen3-ASR-1.7B-gguf";

pub fn catalog() -> Vec<CatalogEntry> {
    use CatalogEntry as E;
    vec![
        E { file: "Qwen3-ASR-1.7B-Q8_0.gguf".into(), label: "1.7B Q8_0 · 2.2GB".into(), repo: REPO_17.into(), size_mb: 2190, recommended: true, exists: false },
        E { file: "Qwen3-ASR-0.6B-Q8_0.gguf".into(), label: "0.6B Q8_0 · 850MB（更快）".into(), repo: REPO_06.into(), size_mb: 850, recommended: false, exists: false },
        E { file: "Qwen3-ASR-1.7B-Q6_K.gguf".into(), label: "1.7B Q6_K · 1.7GB".into(), repo: REPO_17.into(), size_mb: 1690, recommended: false, exists: false },
        E { file: "Qwen3-ASR-1.7B-Q5_K_M.gguf".into(), label: "1.7B Q5_K_M · 1.5GB".into(), repo: REPO_17.into(), size_mb: 1520, recommended: false, exists: false },
        E { file: "Qwen3-ASR-1.7B-Q4_K_M.gguf".into(), label: "1.7B Q4_K_M · 1.3GB".into(), repo: REPO_17.into(), size_mb: 1320, recommended: false, exists: false },
        E { file: "Qwen3-ASR-0.6B-Q6_K.gguf".into(), label: "0.6B Q6_K · 690MB".into(), repo: REPO_06.into(), size_mb: 690, recommended: false, exists: false },
        E { file: "Qwen3-ASR-0.6B-Q5_K_M.gguf".into(), label: "0.6B Q5_K_M · 645MB".into(), repo: REPO_06.into(), size_mb: 645, recommended: false, exists: false },
        E { file: "Qwen3-ASR-0.6B-Q4_K_M.gguf".into(), label: "0.6B Q4_K_M · 590MB".into(), repo: REPO_06.into(), size_mb: 590, recommended: false, exists: false },
        E { file: "Qwen3-ASR-1.7B-BF16.gguf".into(), label: "1.7B BF16 · 4.1GB（全精度）".into(), repo: REPO_17.into(), size_mb: 4080, recommended: false, exists: false },
        E { file: "Qwen3-ASR-0.6B-BF16.gguf".into(), label: "0.6B BF16 · 1.6GB（全精度）".into(), repo: REPO_06.into(), size_mb: 1571, recommended: false, exists: false },
    ]
}

/// 解析自定义输入为可下载的 (repo, file):
/// - 完整 URL: https://huggingface.co/{repo}/resolve/{rev}/{file}
/// - 简写: {org}/{repo-name}/{file}（三段, 文件须 .gguf 结尾）
/// 纯文件名/绝对路径返回 None(本地引用, 无从下载)。
pub fn parse_custom(raw: &str) -> Option<(String, String)> {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix("https://huggingface.co/") {
        // {repo}/resolve/{rev}/{path}
        let mut it = rest.splitn(2, "/resolve/");
        let repo = it.next()?.to_string();
        let after = it.next()?;
        let file = after.split_once('/')?.1; // 跳过 rev, 其后为文件路径
        if repo.contains('/') && file.ends_with(".gguf") && !file.contains("..") {
            return Some((repo, file.to_string()));
        }
        return None;
    }
    let parts: Vec<&str> = raw.split('/').collect();
    if parts.len() == 3 && parts[2].ends_with(".gguf") && !parts[2].contains("..") {
        return Some((format!("{}/{}", parts[0], parts[1]), parts[2].to_string()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::parse_custom;

    #[test]
    fn parses_full_url() {
        let (r, f) = parse_custom("https://huggingface.co/handy-computer/Qwen3-ASR-1.7B-gguf/resolve/main/Qwen3-ASR-1.7B-Q8_0.gguf").unwrap();
        assert_eq!(r, "handy-computer/Qwen3-ASR-1.7B-gguf");
        assert_eq!(f, "Qwen3-ASR-1.7B-Q8_0.gguf");
    }

    #[test]
    fn parses_shorthand() {
        let (r, f) = parse_custom("handy-computer/Qwen3-ASR-1.7B-gguf/Qwen3-ASR-1.7B-Q8_0.gguf").unwrap();
        assert_eq!(r, "handy-computer/Qwen3-ASR-1.7B-gguf");
        assert_eq!(f, "Qwen3-ASR-1.7B-Q8_0.gguf");
    }

    #[test]
    fn rejects_local_refs_and_traversal() {
        assert!(parse_custom("Qwen3-ASR-1.7B-Q8_0.gguf").is_none());
        assert!(parse_custom("/abs/path/x.gguf").is_none());
        assert!(parse_custom("a/b/../etc/x.gguf").is_none());
        assert!(parse_custom("https://huggingface.co/repo/blob/main/x.gguf").is_none());
    }
}
