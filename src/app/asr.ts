// ASR 页域(阶段A 第5步从 main.ts 拆出): 引擎档案增删改用 + 内置引擎(native)调优。
// 2026-11-22: 内置引擎切 transcribe.cpp 进程内(零 Python), 网关管理(启动/停止/日志)已删。
import { uid } from "./util";
import type { AppThis, AsrProfile } from "./types";

export function asrPage() {
  return {
    asrEdit: null as AsrProfile | null,
    asrIsNew: false,
    builtinDirty: false as boolean,
    asrTuningOpen: false,

    builtinSummary(this: AppThis): string[] {
      const be = this.cfg?.builtin_engine;
      if (!be) return [];
      const modelShort = (be.model || "未配置模型").split("/").pop() || be.model;
      return [
        modelShort,
        `节拍 ${be.chunk_size_sec}s`,
      ];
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
