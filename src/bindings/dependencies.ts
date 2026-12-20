// 🛡️ 紫电 AI 桌面工坊 - 算子依赖感知与断点续传强类型契约 (dependencies.ts)
import { invoke } from "@tauri-apps/api/core";

export interface DependencyItem {
  id: string;
  name: string;
  relative_path: string;
  size_bytes: number;
  size_formatted: string;
  sha256: string;
  download_urls: string[];
  is_ready: boolean;
  /** true = 下载后解压进 bin 目录的压缩包（如 cuda12-ort-pack）而非单文件 */
  unpack_to_bin?: boolean;
}

export interface DependencyProgressPayload {
  tool_id: string;
  item_id: string;
  item_name: string;
  downloaded_bytes: number;
  total_bytes: number;
  percent: number;
  phase: "waiting" | "downloading" | "verifying" | "extracting" | "complete";
}

/** 真·硬件判定（与 app_ort::GpuHardwareState 同构，serde 蛇形标签） */
export type GpuHardwareState =
  | { state: "no_nvidia" }
  | { state: "driver_too_old"; cuda_version_raw: number; min_required_raw: number; reason: string }
  | { state: "cuda_pack_missing"; cuda_version_raw: number; compute_major: number; reason: string }
  | { state: "cuda_ready"; cuda_version_raw: number; compute_major: number };

export interface GpuRuntimeStatus {
  hardware: GpuHardwareState;
  pack: DependencyItem;
  /** 驱动最低版本提示（如 "≥ 576.02"） */
  min_driver_note: string;
}

/** 检查指定算子所需依赖在本地的就绪状态 */
export async function checkToolDependencies(toolId: string): Promise<DependencyItem[]> {
  return await invoke<DependencyItem[]>("check_tool_dependencies", { toolId });
}

/** 触发工具依赖批量流式下载 (支持断点续传) */
export async function downloadToolDependencies(toolId: string): Promise<boolean> {
  return await invoke<boolean>("download_tool_dependencies", { toolId });
}

/** 紧急取消当前正在执行的依赖下载 */
export async function cancelDependencyDownloads(): Promise<boolean> {
  return await invoke<boolean>("cancel_dependency_downloads");
}

/** 硬件状态胶囊数据源：驱动/算力/加速包三重实测判定 */
export async function getGpuRuntimeStatus(): Promise<GpuRuntimeStatus> {
  return await invoke<GpuRuntimeStatus>("get_gpu_runtime_status");
}

/** 下载 cuda12-ort-pack.zip 并解压进 Data\bin（重启后生效） */
export async function downloadCudaPack(): Promise<boolean> {
  return await invoke<boolean>("download_cuda_pack");
}
