<script setup lang="ts">
import { computed, onMounted } from 'vue';
import { useUIStore } from '../../store/uiStore';
import ShinyText from '../effects/ShinyText.vue';
import {
  LayoutDashboard,
  Languages,
  Film,
  Zap,
  FileText,
  Scan,
  PanelLeftClose,
  PanelLeftOpen,
  MessageSquareHeart,
  Terminal
} from 'lucide-vue-next';

const ui = useUIStore();

onMounted(() => {
  void ui.loadGpuStatus();
});

// 1. 核心工作台矩阵
const mainWorkbenches = [
  { id: 'home', label: '工坊主页', icon: LayoutDashboard },
  { id: 'trans', label: '离线高精翻译', icon: Languages },
  { id: 'upscale', label: '4K/8K 图像超分', icon: Scan },
  { id: 'format', label: '全能格式转换', icon: Zap },
  { id: 'pdf', label: 'PDF 智能解析', icon: FileText },
  { id: 'asr', label: '视频字幕生成', icon: Film },
];

const switchView = (id: string) => {
  ui.navigateToTool(id as any);
};

// 2. 🛡️ CUDA 状态胶囊（完整沿用主页那套 4 态判定与点击行为，只换成侧边栏尺度）
interface GpuCapsule {
  label: string;
  tone: string;
  title: string;
  /** none = 无可执行动作（光标不显示可点）；toast / gate = 有动作 */
  action: 'none' | 'toast' | 'gate';
}

const gpuCapsule = computed<GpuCapsule | null>(() => {
  const status = ui.gpuStatus;
  if (!status) return null;
  switch (status.hardware.state) {
    case 'no_nvidia':
      return {
        label: 'CPU 模式',
        tone: 'bg-white/[0.03] border border-white/10 text-[#8b999b] cursor-default',
        title: '本机未检测到可用 NVIDIA 驱动栈，推理走 CPU EP',
        action: 'none',
      };
    case 'driver_too_old':
      return {
        label: `升级驱动 ≥ ${status.min_driver_note}`,
        tone: 'bg-amber-500/10 hover:bg-amber-500/20 border border-amber-500/30 text-amber-300 hover:text-white cursor-pointer active:scale-95',
        title: `${status.hardware.reason}；请升级 NVIDIA 驱动至 ${status.min_driver_note} 或更新`,
        action: 'toast',
      };
    case 'cuda_pack_missing':
      return {
        label: '开启 GPU 加速',
        tone: 'bg-[#02c3b4]/15 hover:bg-[#02c3b4]/25 border border-[#02c3b4]/50 hover:border-[#02c3b4]/80 text-[#02c3b4] hover:text-white cursor-pointer active:scale-95',
        title: status.hardware.reason || '下载 CUDA 加速包以启用 GPU EP',
        action: 'gate',
      };
    case 'cuda_ready':
      return {
        label: '⚡ CUDA 加速已就绪',
        tone: 'bg-emerald-500/10 border border-emerald-500/30 text-emerald-300 cursor-default',
        title: 'CUDA EP 依赖齐备，推理优先走 GPU',
        action: 'none',
      };
    default:
      return null;
  }
});

// 收起态统一用图标方形按钮；展开态用贴边整行按钮。
const bottomRowClass = computed(() =>
  ui.侧边栏收起 ? 'h-8 w-9 mx-auto justify-center px-0' : 'h-8 w-full justify-start gap-1.5 px-2.5'
);

const handleGpuCapsuleClick = () => {
  const status = ui.gpuStatus;
  if (!status) return;
  switch (status.hardware.state) {
    case 'driver_too_old':
      ui.弹出提示(`🚨 ${status.hardware.reason}；请升级 NVIDIA 驱动至 ${status.min_driver_note} 或更新`, 'info');
      break;
    case 'cuda_pack_missing':
      ui.openDependencyModal('cuda-pack', [status.pack]);
      break;
    default:
      break;
  }
};
</script>

<template>
  <aside
    class="fixed left-0 top-0 bottom-0 bg-[#182022]/70 backdrop-blur-2xl flex flex-col pt-2.5 pb-3 z-50 transition-all duration-300 ease-in-out select-none border-r border-white/[0.06]"
    :class="ui.侧边栏收起 ? 'w-[64px]' : 'w-[236px]'"
  >
    <!-- ==================== 顶部品牌与切换开关 ==================== -->
    <div class="px-2.5 h-10 mb-2 flex items-center justify-between pointer-events-auto shrink-0 relative z-50" style="-webkit-app-region: no-drag !important;">
      <!-- 展开态头部 -->
      <div v-if="!ui.侧边栏收起" class="flex items-center justify-between w-full">
        <div
          @click="ui.navigateToTool('home')"
          class="cursor-pointer hover:opacity-80 active:scale-95 transition-all flex items-center gap-2 pl-1"
          title="返回紫电主页"
        >
          <div class="w-7 h-7 rounded-lg bg-gradient-to-tr from-[#bc05ff] to-[#DCA54C] flex items-center justify-center shadow-[0_0_12px_rgba(188,5,255,0.4)]">
            <Zap :size="15" class="text-white fill-white" />
          </div>
          <ShinyText
            text="紫电 AI"
            :speed="3.5"
            :spread="150"
            color="#f2f2ef"
            shine-color="#DCA54C"
            class="text-[17px] font-black tracking-tight"
          />
        </div>
        <button
          type="button"
          @click.stop="ui.切换侧边栏"
          class="w-8 h-8 rounded-lg text-[#8b999b] hover:text-white hover:bg-white/[0.08] active:scale-90 flex items-center justify-center transition-all cursor-pointer shrink-0"
          title="收起侧边栏"
        >
          <PanelLeftClose :size="16" class="stroke-[2.2]" />
        </button>
      </div>

      <!-- 收起态头部 -->
      <div v-else class="flex items-center justify-center w-full">
        <button
          type="button"
          @click.stop="ui.切换侧边栏"
          class="w-9 h-9 rounded-xl bg-white/[0.04] hover:bg-white/[0.1] active:scale-90 border border-white/10 hover:border-[#02c3b4]/50 text-[#8b999b] hover:text-[#02c3b4] flex items-center justify-center transition-all cursor-pointer group relative"
          title="展开侧边栏"
        >
          <PanelLeftOpen :size="16" class="stroke-[2.2]" />
          <div class="absolute left-12 bg-black/90 text-white font-bold text-[11px] px-2.5 py-1 rounded-lg border border-white/15 whitespace-nowrap opacity-0 pointer-events-none group-hover:opacity-100 transition-opacity duration-150 shadow-xl z-50">
            展开侧边栏
          </div>
        </button>
      </div>
    </div>

    <!-- 中部菜单滚动区 -->
    <div
      class="flex-1 overflow-y-auto overflow-x-hidden px-2 space-y-1.5 pointer-events-auto"
      :class="ui.侧边栏收起 ? 'scrollbar-hide' : 'custom-scrollbar'"
      style="-webkit-app-region: no-drag;"
    >
      <div
        v-for="item in mainWorkbenches"
        :key="item.id"
        @click="switchView(item.id)"
        class="relative flex items-center rounded-2xl cursor-pointer transition-all duration-150 border select-none group"
        :class="[
          ui.侧边栏收起 ? 'justify-center p-2.5' : 'justify-between px-3 py-2.5',
          ui.currentView === item.id
            ? 'bg-white/[0.08] border-[#02c3b4]/40 text-white font-bold shadow-[0_4px_20px_rgba(2,195,180,0.15)]'
            : 'border-transparent text-[#8b999b] hover:bg-white/[0.04] hover:text-[#f2f2ef] font-medium'
        ]"
      >
        <div class="flex items-center gap-2.5 min-w-0">
          <component
            :is="item.icon"
            :size="17"
            :class="[
              ui.currentView === item.id
                ? 'text-[#02c3b4] stroke-[2.5]'
                : 'text-[#8b999b] group-hover:text-white stroke-[2]'
            ]"
          />
          <span v-if="!ui.侧边栏收起" class="text-[13px] tracking-wide truncate">{{ item.label }}</span>
        </div>

        <div v-if="!ui.侧边栏收起" class="flex items-center gap-1.5 shrink-0">
          <span
            v-if="ui.currentView === item.id"
            class="w-1.5 h-1.5 rounded-full bg-[#02c3b4] shadow-[0_0_8px_#02c3b4]"
          />
        </div>

        <div
          v-if="ui.侧边栏收起"
          class="absolute left-14 bg-black/90 text-white font-bold text-xs px-2.5 py-1 rounded-lg border border-white/15 whitespace-nowrap opacity-0 pointer-events-none group-hover:opacity-100 transition-opacity duration-150 shadow-xl z-50"
        >
          {{ item.label }}
        </div>
      </div>

    </div>

    <!-- ==================== 底部锚定区：CUDA 胶囊 / 联系作者 / 日志反馈 ==================== -->
    <div
      class="mt-auto shrink-0 space-y-1.5 px-2 pt-2 border-t border-white/[0.04] pointer-events-auto"
      style="-webkit-app-region: no-drag;"
    >
      <!-- CUDA 状态胶囊：4 态判定与点击行为与主页胶囊一致 -->
      <button
        v-if="gpuCapsule"
        type="button"
        @click="handleGpuCapsuleClick"
        class="relative group flex items-center rounded-xl border text-[11px] font-bold tracking-wide whitespace-nowrap transition-all duration-200"
        :class="[gpuCapsule.tone, bottomRowClass]"
        :title="gpuCapsule.title"
      >
        <Zap :size="13" class="stroke-[2.2] shrink-0" />
        <span v-if="!ui.侧边栏收起">{{ gpuCapsule.label }}</span>
        <div
          v-if="ui.侧边栏收起"
          class="absolute left-11 bg-black/90 text-white font-bold text-[11px] px-2.5 py-1 rounded-lg border border-white/15 whitespace-nowrap opacity-0 pointer-events-none group-hover:opacity-100 transition-opacity duration-150 shadow-xl z-50"
        >
          {{ gpuCapsule.label }}
        </div>
      </button>

      <!-- 联系作者（细边框低调按钮，打开原有 FeedbackModal） -->
      <button
        type="button"
        @click="ui.showFeedbackModal = true"
        class="relative group flex items-center rounded-xl border border-white/[0.08] hover:border-white/20 hover:bg-white/[0.05] text-[#8b999b] hover:text-white text-[12px] font-bold whitespace-nowrap transition-all duration-200 active:scale-95 cursor-pointer"
        :class="bottomRowClass"
        title="联系作者（微信扫码）"
      >
        <MessageSquareHeart :size="13" class="text-rose-400 stroke-[2] shrink-0" />
        <span v-if="!ui.侧边栏收起">联系作者</span>
        <div
          v-if="ui.侧边栏收起"
          class="absolute left-11 bg-black/90 text-white font-bold text-[11px] px-2.5 py-1 rounded-lg border border-white/15 whitespace-nowrap opacity-0 pointer-events-none group-hover:opacity-100 transition-opacity duration-150 shadow-xl z-50"
        >
          联系作者
        </div>
      </button>

      <!-- 日志反馈（极克制的小终端图标按钮，打开原有 LogReportModal） -->
      <button
        type="button"
        @click="ui.showLogModal = true"
        class="relative group flex items-center rounded-xl border border-white/[0.08] hover:border-[#02c3b4]/50 hover:bg-[#02c3b4]/10 text-[#8b999b] hover:text-[#02c3b4] text-[12px] font-bold whitespace-nowrap transition-all duration-200 active:scale-95 cursor-pointer"
        :class="bottomRowClass"
        title="日志与诊断反馈"
      >
        <Terminal :size="13" class="stroke-[2] shrink-0" />
        <span v-if="!ui.侧边栏收起">日志反馈</span>
        <div
          v-if="ui.侧边栏收起"
          class="absolute left-11 bg-black/90 text-white font-bold text-[11px] px-2.5 py-1 rounded-lg border border-white/15 whitespace-nowrap opacity-0 pointer-events-none group-hover:opacity-100 transition-opacity duration-150 shadow-xl z-50"
        >
          日志与诊断反馈
        </div>
      </button>
    </div>
  </aside>
</template>
