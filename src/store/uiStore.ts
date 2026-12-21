import { defineStore } from "pinia";
import { ref } from "vue";
import {
  checkToolDependencies,
  getGpuRuntimeStatus,
  type DependencyItem,
  type GpuRuntimeStatus,
} from "../bindings/index";

const USAGE_STORAGE_KEY = "zidian_tool_usage_counts";
const DEFAULT_INITIAL_COUNTS: Record<string, number> = {
  trans: 14,
  upscale: 12,
  asr: 10,
  pdf: 8,
  format: 6,
};

export const useUIStore = defineStore("ui", () => {
  const currentView = ref<"home" | "format" | "pdf" | "asr" | "upscale" | "trans">("home");
  const showRadar = ref(false);
  const radarMode = ref<"global" | "local">("global");
  const toast消息 = ref<string | null>(null);
  const toast类型 = ref<"success" | "error" | "info">("success");
  const toast显示 = ref(false);
  const 侧边栏收起 = ref(false);
  let toast定时器: number | null = null;

  // 🌟 全局「联系作者 / 日志反馈」弹窗开关：两个弹窗挂在 App.vue，
  // 因此侧边栏底部按钮在任意工具页都能直接打开，无需各页各自挂载。
  const showFeedbackModal = ref(false);
  const showLogModal = ref(false);

  // 🛡️ GPU 运行状态胶囊数据源（全局唯一一份，侧边栏底部消费）。
  const gpuStatus = ref<GpuRuntimeStatus | null>(null);

  /** 幂等拉取 GPU 实测状态；探测失败只记警告并让胶囊隐藏，绝不弹窗阻断。 */
  const loadGpuStatus = async () => {
    if (gpuStatus.value) return;
    try {
      gpuStatus.value = await getGpuRuntimeStatus();
    } catch (e) {
      console.warn("⚠️ GPU 硬件状态探测异常（胶囊隐藏）:", e);
    }
  };

  // 🛡️ 依赖与模型门禁拦截状态机
  const isDependencyModalOpen = ref(false);
  const dependencyTargetTool = ref<string | null>(null);
  const dependencyItems = ref<DependencyItem[]>([]);
  const dependencyCallback = ref<(() => void) | null>(null);

  const openDependencyModal = (
    toolId: string,
    items: DependencyItem[],
    callback?: () => void
  ) => {
    dependencyTargetTool.value = toolId;
    dependencyItems.value = items;
    dependencyCallback.value = callback || null;
    isDependencyModalOpen.value = true;
  };

  const closeDependencyModal = () => {
    isDependencyModalOpen.value = false;
    dependencyTargetTool.value = null;
    dependencyItems.value = [];
    dependencyCallback.value = null;
  };

  const navigateToTool = async (
    toolId: "home" | "format" | "pdf" | "asr" | "upscale" | "trans",
    onReady?: () => void
  ) => {
    recordToolUsage(toolId);
    if (toolId === "home") {
      currentView.value = toolId;
      onReady?.();
      return;
    }
    try {
      const deps = await checkToolDependencies(toolId);
      const missingDeps = deps.filter((d) => !d.is_ready);
      if (missingDeps.length > 0) {
        openDependencyModal(toolId, deps, () => {
          currentView.value = toolId;
          onReady?.();
        });
        return;
      }
    } catch (e) {
      console.warn(`⚠️ 依赖探测异常，尝试常规直通:`, e);
    }
    currentView.value = toolId;
    onReady?.();
  };

  const 弹出提示 = (消息: string, 类型: "success" | "error" | "info" = "success") => {
    toast消息.value = 消息;
    toast类型.value = 类型;
    toast显示.value = true;
    if (toast定时器) {
      clearTimeout(toast定时器);
      toast定时器 = null;
    }
    toast定时器 = window.setTimeout(() => {
      toast显示.value = false;
    }, 2500);
  };

  const 切换侧边栏 = () => {
    侧边栏收起.value = !侧边栏收起.value;
  };

  const loadUsageCounts = (): Record<string, number> => {
    try {
      const raw = localStorage.getItem(USAGE_STORAGE_KEY);
      if (raw) {
        return { ...DEFAULT_INITIAL_COUNTS, ...JSON.parse(raw) };
      }
    } catch (e) {
      console.warn("⚠️ 读取工具使用频次异常:", e);
    }
    return { ...DEFAULT_INITIAL_COUNTS };
  };

  const toolUsageCounts = ref<Record<string, number>>(loadUsageCounts());

  const recordToolUsage = (toolId: string) => {
    const current = toolUsageCounts.value[toolId] || 0;
    const nextCounts = {
      ...toolUsageCounts.value,
      [toolId]: current + 1,
    };
    toolUsageCounts.value = nextCounts;
    try {
      localStorage.setItem(USAGE_STORAGE_KEY, JSON.stringify(nextCounts));
    } catch (e) {
      console.warn("⚠️ 写入工具使用频次异常:", e);
    }
  };

  return {
    currentView,
    showRadar,
    radarMode,
    toast消息,
    toast类型,
    toast显示,
    弹出提示,
    showFeedbackModal,
    showLogModal,
    gpuStatus,
    loadGpuStatus,
    侧边栏收起,
    切换侧边栏,
    toolUsageCounts,
    recordToolUsage,
    isDependencyModalOpen,
    dependencyTargetTool,
    dependencyItems,
    dependencyCallback,
    openDependencyModal,
    closeDependencyModal,
    navigateToTool,
  };
});
