// 🛡️ 紫电 AI 桌面工坊 - 端到端强类型契约门面中枢 (bindings/index.ts)
import { invoke } from "@tauri-apps/api/core";
import { runFormatConvert } from "./tools/format-converter";
import { parsePdf } from "./tools/pdf-parse";
import { runVideoSubtitle, probeVideo } from "./tools/video-subtitle";
import { runUpscale48k } from "./tools/upscale-48k";
import { runTranslation, runImageTranslation } from "./tools/translation";
import {
  checkToolDependencies,
  downloadToolDependencies,
  cancelDependencyDownloads,
  getGpuRuntimeStatus,
  downloadCudaPack,
} from "./dependencies";

export * from "./tools/format-converter";
export * from "./tools/pdf-parse";
export * from "./tools/video-subtitle";
export * from "./tools/upscale-48k";
export * from "./tools/translation";
export * from "./dependencies";

export async function isPortable(): Promise<boolean> {
  return await invoke<boolean>("is_portable");
}

export async function getLogDirPath(): Promise<string> {
  return await invoke<string>("get_log_dir_path");
}

export async function openLogDir(): Promise<boolean> {
  return await invoke<boolean>("open_log_dir");
}

export async function getDiagnosticReport(): Promise<string> {
  return await invoke<string>("get_diagnostic_report");
}

export async function getHardwareFingerprint(): Promise<string> {
  return await invoke<string>("get_hardware_fingerprint");
}

export async function cancelCurrentTask(): Promise<boolean> {
  return await invoke<boolean>("cancel_current_task");
}

export const commands = {
  isPortable,
  getLogDirPath,
  openLogDir,
  getDiagnosticReport,
  runFormatConvert,
  parsePdf,
  probeVideo,
  runVideoSubtitle,
  runUpscale48k,
  runTranslation,
  runImageTranslation,
  cancelCurrentTask,
  getHardwareFingerprint,
  checkToolDependencies,
  downloadToolDependencies,
  cancelDependencyDownloads,
  getGpuRuntimeStatus,
  downloadCudaPack,
};
