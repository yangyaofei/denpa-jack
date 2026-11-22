// ASR 页域(阶段A 第5步从 main.ts 拆出): 引擎档案增删改用 + 内置引擎(native)调优。
// 2026-11-22: 内置引擎切 transcribe.cpp 进程内(零 Python), 网关管理(启动/停止/日志)已删。
// B4: 模型目录下拉(预设量化矩阵)+HF 下载(进度轮询)。
import { uid } from "./util";
import { invoke } from "@tauri-apps/api/core";
import type { AppThis, AsrProfile, CatalogEntryT, DownloadStateT } from "./types";

export function asrPage() {
  return {
    asrEdit: null as AsrProfile | null,
    asrIsNew: false,
    builtinDirty: false as boolean,
    asrTuningOpen: false,
    // B4: 模型目录(预设清单) + 下载状态轮询
    modelCatalog: [] as CatalogEntryT[],
    dlState: null as DownloadStateT | null,
    dlTimer: 0 as ReturnType<typeof setInterval> | 0,

    builtinSummary(this: AppThis): string[] {
      const be = this.cfg?.builtin_engine;
      if (!be) return [];
      const modelShort = (be.model || "未配置模型").split("/").pop() || be.model;
      return [
        modelShort,
        `出字 ${be.chunk_size_sec}s`,
      ];
    },

    // ── B4: 模型目录与下载 ──
    // 下拉当前值: 选中预设=文件名; 命不中预设(自定义路径/URL)=__custom__
    modelSelectValue(this: AppThis): string {
      const be = this.cfg?.builtin_engine;
      if (!be) return "__custom__";
      return this.modelCatalog.some((e) => e.file === be.model) ? be.model : "__custom__";
    },
    // 下载目标(选中且未在本地 / 自定义 HF 地址可解析)
    dlTarget(this: AppThis): CatalogEntryT | { file: string; repo: string } | null {
      const be = this.cfg?.builtin_engine;
      if (!be) return null;
      const hit = this.modelCatalog.find((e) => e.file === be.model);
      if (hit && !hit.exists) return hit;
      const m = be.model.match(/^https:\/\/huggingface\.co\/([^/]+\/[^/]+)\/resolve\/[^/]+\/([^/]+\.gguf)$/);
      if (m) return { repo: m[1], file: m[2] };
      return null;
    },
    async pickModel(this: AppThis, ev: Event) {
      const v = (ev.target as HTMLSelectElement).value;
      if (v === "__custom__" || !this.cfg) return; // 自定义走输入框, 不改值
      this.cfg.builtin_engine.model = v;
      this.markBuiltinDirty();
      await this.saveCfg();
    },
    async loadCatalog(this: AppThis) {
      try {
        this.modelCatalog = (await invoke("builtin_catalog")) as CatalogEntryT[];
      } catch (e) {
        console.warn("builtin_catalog failed", e);
      }
      // 已有下载在跑(如重启后恢复轮询)
      this.pollDownload();
    },
    async startDownload(this: AppThis) {
      const t = this.dlTarget();
      if (!t) return;
      try {
        await invoke("model_download", { repo: t.repo, file: t.file });
        this.pollDownload();
      } catch (e) {
        this.error = String(e);
      }
    },
    pollDownload(this: AppThis) {
      if (this.dlTimer) clearInterval(this.dlTimer);
      const tick = async () => {
        try {
          this.dlState = (await invoke("model_download_state")) as DownloadStateT | null;
        } catch { /* 轮询失败下次再试 */ }
        const active = this.dlState?.status === "downloading";
        if (!active && this.dlTimer) {
          clearInterval(this.dlTimer);
          this.dlTimer = 0;
          // 完成→刷新目录(exists)+清自定义 URL(指向文件名)
          if (this.dlState?.status === "done") {
            await this.loadCatalog();
            const be = this.cfg?.builtin_engine;
            if (be && this.dlState.file && be.model.includes("huggingface.co")) {
              be.model = this.dlState.file;
              await this.saveCfg();
            }
          }
        }
      };
      tick();
      if (!this.dlTimer) this.dlTimer = setInterval(tick, 1000);
    },

    // ── ASR 档案 ──
    newAsr(this: AppThis) {
      this.asrIsNew = true;
      this.asrEdit = { id: uid(), name: "新引擎", provider: "volcengine", api_key: "", base_url: "" };
    },
    editAsr(this: AppThis, p: AsrProfile) { this.asrIsNew = false; this.asrEdit = JSON.parse(JSON.stringify(p)); },
    async delAsr(this: AppThis, p: AsrProfile) {
      if (!this.cfg) return;
      this.cfg.asr_profiles = this.cfg.asr_profiles.filter((x) => x.id !== p.id);
      if (this.cfg.active_asr_id === p.id) this.cfg.active_asr_id = this.cfg.asr_profiles[0]?.id ?? "";
      await this.saveCfg();
    },
    async useAsr(this: AppThis, p: AsrProfile | { id: string }) {
      if (!this.cfg) return;
      this.cfg.active_asr_id = p.id;
      await this.saveCfg();
      // 内置引擎(native)模型常驻+启动预热, 切换即用——无需任何拉起动作
    },
    markBuiltinDirty(this: AppThis) {
      this.builtinDirty = true;
    },

    async saveAsr(this: AppThis) {
      if (!this.cfg || !this.asrEdit) return;
      // Key 回写全局池
      if (this.asrEdit.api_key.trim() && !this.cfg.keys.includes(this.asrEdit.api_key.trim())) {
        this.cfg.keys.push(this.asrEdit.api_key.trim());
      }
      const i = this.cfg.asr_profiles.findIndex((x) => x.id === this.asrEdit!.id);
      if (i >= 0) this.cfg.asr_profiles[i] = this.asrEdit;
      else this.cfg.asr_profiles.push(this.asrEdit);
      if (!this.cfg.active_asr_id) this.cfg.active_asr_id = this.asrEdit.id;
      this.asrEdit = null;
      await this.saveCfg();
    },
    async switchAsr(this: AppThis, ev: Event) {
      if (!this.cfg) return;
      this.cfg.active_asr_id = (ev.target as HTMLSelectElement).value;
      await this.saveCfg();
    },
  };
}
