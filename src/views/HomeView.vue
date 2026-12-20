<script setup lang="ts">
import { ref, computed, onMounted } from 'vue';
import { useUIStore } from '../store/uiStore';
import { openUrl } from '@tauri-apps/plugin-opener';
import { getGpuRuntimeStatus, type GpuRuntimeStatus } from '../bindings';
import Aurora from '../components/effects/Aurora.vue';
import DotField from '../components/effects/DotField.vue';
import GradientText from '../components/effects/GradientText.vue';
import ChromaGrid, { type ChromaCardItem } from '../components/effects/ChromaGrid.vue';
import FeedbackModal from '../components/modals/FeedbackModal.vue';
import LogReportModal from '../components/modals/LogReportModal.vue';
import translationCoverSvg from '../assets/tools/translation/cover.svg';
import upscaleCoverSvg from '../assets/tools/upscale-48k/cover.svg';
import videoCoverSvg from '../assets/tools/video-subtitle/cover.svg';
import pdfCoverSvg from '../assets/tools/pdf-parse/cover.svg';
import formatCoverSvg from '../assets/tools/format-converter/cover.svg';
import {
  FileText,
  Search,
  Sparkles,
  Scan,
  Globe,
  Languages,
  MessageSquareHeart,
  Terminal,
  Zap
} from 'lucide-vue-next';

const ui = useUIStore();
const showFeedbackModal = ref(false);
const showLogModal = ref(false);

// 🛡️ GPU 硬件状态胶囊：真·驱动/算力/加速包三重实测判定（get_gpu_runtime_status）。
const gpuStatus = ref<GpuRuntimeStatus | null>(null);

const capsuleLabel = computed(() => {
  const state = gpuStatus.value?.hardware.state;
  switch (state) {
    case 'no_nvidia':
      return 'CPU 模式';
    case 'driver_too_old':
      return '驱动版本偏低（CPU）';
    case 'cuda_pack_missing':
      return '检测到 N 卡 · 开启 GPU 加速';
    case 'cuda_ready':
      return '⚡ CUDA 加速已就绪';
    default:
      return '';
  }
});

const capsuleClass = computed(() => {
  const state = gpuStatus.value?.hardware.state;
  switch (state) {
    case 'no_nvidia':
      return 'h-9 sm:h-10 px-3.5 sm:px-4 rounded-xl sm:rounded-2xl bg-white/[0.03] border border-white/10 text-[#8b999b] font-bold text-xs tracking-wide transition-all duration-200 flex items-center gap-1.5 shrink-0 cursor-default shadow-md';
    case 'driver_too_old':
      return 'h-9 sm:h-10 px-3.5 sm:px-4 rounded-xl sm:rounded-2xl bg-amber-500/10 hover:bg-amber-500/20 border border-amber-500/30 hover:border-amber-500/60 text-amber-300 hover:text-white font-bold text-xs tracking-wide transition-all duration-200 active:scale-95 flex items-center gap-1.5 shrink-0 cursor-pointer shadow-md';
    case 'cuda_pack_missing':
      return 'h-9 sm:h-10 px-3.5 sm:px-4 rounded-xl sm:rounded-2xl bg-[#02c3b4]/15 hover:bg-[#02c3b4]/25 border border-[#02c3b4]/50 hover:border-[#02c3b4]/80 text-[#02c3b4] hover:text-white font-bold text-xs tracking-wide transition-all duration-200 active:scale-95 flex items-center gap-1.5 shrink-0 cursor-pointer shadow-[0_0_16px_rgba(2,195,180,0.2)] hover:scale-[1.02]';
    case 'cuda_ready':
      return 'h-9 sm:h-10 px-3.5 sm:px-4 rounded-xl sm:rounded-2xl bg-emerald-500/10 border border-emerald-500/30 text-emerald-300 font-bold text-xs tracking-wide transition-all duration-200 flex items-center gap-1.5 shrink-0 cursor-default shadow-md';
    default:
      return 'h-9 sm:h-10 px-3.5 sm:px-4 rounded-xl sm:rounded-2xl bg-white/[0.03] border border-white/10 text-[#8b999b] font-bold text-xs tracking-wide flex items-center gap-1.5 shrink-0';
  }
});

const handleGpuCapsuleClick = () => {
  const status = gpuStatus.value;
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

onMounted(async () => {
  try {
    gpuStatus.value = await getGpuRuntimeStatus();
  } catch (e) {
    console.warn('⚠️ GPU 硬件状态探测异常（胶囊隐藏）:', e);
  }
});

// 1. 全库工具注册表 (离线高精翻译排头位)
interface ToolItem {
  id: string;
  name: string;
  image?: string;
  subtitle: string;
  category: 'core' | 'document' | 'media' | 'system';
  desc: string;
  viewTarget?: 'trans' | 'upscale' | 'asr' | 'format' | 'pdf';
}

const masterToolList: ToolItem[] = [
  {
    id: 'trans',
    name: '离线高精翻译',
    image: translationCoverSvg,
    subtitle: '38 语种神经互译、专业术语锁词与截图 OCR',
    category: 'core',
    desc: '38 语种高精神经互译、术语库锁词与图像 OCR 即时翻译',
    viewTarget: 'trans',
  },
  {
    id: 'upscale',
    name: '4K/8K 图像超分',
    image: upscaleCoverSvg,
    subtitle: 'GPU/CPU 自适应直推、智能 4K/8K 封顶与透明通道保真',
    category: 'media',
    desc: 'GPU/CPU 自适应直推、智能 4K/8K 封顶与透明通道高保真重建',
    viewTarget: 'upscale',
  },
  {
    id: 'asr',
    name: '视频字幕生成',
    image: videoCoverSvg,
    subtitle: '端侧离线语音识别、双语神经翻译与智能硬压（GPU 优先 CPU 兜底）',
    category: 'media',
    desc: '端侧离线语音识别、双语神经翻译与智能硬压（GPU 优先 CPU 兜底）',
    viewTarget: 'asr',
  },
  {
    id: 'pdf',
    name: 'PDF 智能解析',
    image: pdfCoverSvg,
    subtitle: '双轨排版重构、公式转写与表格还原',
    category: 'document',
    desc: '双轨多模态排版重构、公式转写与表格还原',
    viewTarget: 'pdf',
  },
  {
    id: 'format',
    name: '全能格式转换',
    image: formatCoverSvg,
    subtitle: '音频解密、结构数据、电子书与图标',
    category: 'core',
    desc: '音频解密、表格清洗、电子书与原生图标转换',
    viewTarget: 'format',
  },
];

// 2. Top 3 旗舰卡片流
const flagshipTools = computed<ChromaCardItem[]>(() => {
  const sorted = [...masterToolList].sort((a, b) => {
    const countA = ui.toolUsageCounts[a.id] || 0;
    const countB = ui.toolUsageCounts[b.id] || 0;
    return countB - countA;
  });

  return sorted.slice(0, 3).map((t) => ({
    id: t.id,
    image: t.image,
    title: t.name,
    subtitle: t.subtitle,
    viewTarget: t.viewTarget,
  }));
});

// 3. 分类与搜索
const searchQuery = ref('');
const activeCategory = ref('all');

const categoryList = [
  { id: 'all', label: '全部工具', icon: Sparkles },
  { id: 'core', label: '核心工具/翻译', icon: Languages },
  { id: 'media', label: '音视频/超分', icon: Scan },
  { id: 'document', label: '文档重构', icon: FileText },
];

const filteredTools = computed(() => {
  const q = searchQuery.value.trim().toLowerCase();
  return masterToolList.filter((tool) => {
    const matchCategory = activeCategory.value === 'all' || tool.category === activeCategory.value;
    const matchSearch =
      !q ||
      tool.name.toLowerCase().includes(q) ||
      tool.desc.toLowerCase().includes(q);
    return matchCategory && matchSearch;
  });
});

const handleToolClick = (tool: ToolItem) => {
  if (tool.viewTarget) {
    ui.navigateToTool(tool.viewTarget);
  } else {
    ui.弹出提示(`💡 [${tool.name}] 正在端侧并网构建中，敬请期待...`, 'info');
  }
};

const handleChromaClick = (item: ChromaCardItem) => {
  if (item.viewTarget) {
    ui.navigateToTool(item.viewTarget as any);
  } else {
    ui.弹出提示('💡 该算子正在端侧并网构建中...', 'info');
  }
};

const openOfficialWebsite = async () => {
  try {
    await openUrl('https://geantendormi.top/');
  } catch {
    window.open('https://geantendormi.top/', '_blank');
  }
};
</script>

<template>
  <div class="relative w-full h-full overflow-hidden bg-[#20292b] text-[#f5f5f3] select-none font-sans flex flex-col">
    <!-- 1. 极光背景 -->
    <div class="absolute inset-0 pointer-events-none z-0 overflow-hidden">
      <Aurora
        :speed="0.8"
        :amplitude="1.2"
        :color-stops="['#101e21', '#02c3b4', '#00d2ff']"
        class="absolute inset-0 opacity-40"
      />
    </div>

    <!-- 2. 点阵流光大网格 -->
    <div class="absolute inset-0 pointer-events-none z-0 overflow-hidden">
      <DotField
        :dot-radius="1.5"
        :dot-spacing="14"
        :bulge-strength="67"
        :glow-radius="200"
        gradient-from="rgba(0, 255, 169, 0.45)"
        gradient-to="rgba(0, 210, 255, 0.35)"
        glow-color="#00ffa9"
        class="absolute inset-0 opacity-80"
      />
    </div>

    <!-- 3. 视窗容器 -->
    <div
      class="relative z-10 w-full h-full overflow-y-auto custom-scrollbar pt-10 pb-8 transition-all duration-300 ease-in-out pointer-events-auto"
      :class="ui.侧边栏收起 ? 'pl-[112px] pr-8 sm:pr-12' : 'pl-[280px] pr-8 sm:pr-12'"
    >
      <div class="max-w-[1580px] w-full mx-auto space-y-8 flex flex-col justify-between pt-1">
        <!-- 上半区：4:8 黄金栅格 -->
        <section class="grid grid-cols-1 lg:grid-cols-12 gap-8 lg:gap-10 items-center">
          <!-- 左翼：大字标与理念 -->
          <div class="lg:col-span-5 flex flex-col justify-center space-y-5 pl-1 sm:pl-2">
            <div>
              <GradientText
                text="紫电AI"
                :colors="['#A5F3FC', '#D8B4F8', '#A5F3FC', '#D8B4F8']"
                :animation-speed="6"
                class="text-5xl sm:text-6xl lg:text-[68px] font-black tracking-tight"
              />
            </div>
            <p class="text-slate-200 text-sm sm:text-[15px] leading-[1.7] max-w-md font-sans">
              <span class="block text-slate-300">不执着于单点技术的极致拔尖，而是通过全系统协同优化</span>
              <span class="block text-slate-100 mt-1">让 <span class="text-[#ffb74d] font-bold">廉价 AI + 极致框架</span> 创造最大化生产力</span>
            </p>

            <!-- 🌟 优化后平铺一排的功能按钮组 (flex-nowrap) -->
            <div class="flex items-center gap-2.5 pt-2 flex-nowrap w-full overflow-x-auto scrollbar-hide">
              <button
                type="button"
                @click="openOfficialWebsite"
                class="h-9 sm:h-10 px-3.5 sm:px-4 rounded-xl sm:rounded-2xl bg-white/[0.05] hover:bg-white/[0.1] border border-white/15 hover:border-[#02c3b4]/60 text-white font-bold text-xs tracking-wide transition-all duration-200 active:scale-95 flex items-center gap-1.5 shrink-0 cursor-pointer shadow-[0_8px_24px_rgba(0,0,0,0.35)] hover:scale-[1.02]"
                title="访问官方网站 (https://geantendormi.top/)"
              >
                <Globe :size="14" class="text-[#02c3b4] stroke-[2.2]" />
                <span>官方网站</span>
              </button>
              <button
                type="button"
                @click="showFeedbackModal = true"
                class="h-9 sm:h-10 px-3.5 sm:px-4 rounded-xl sm:rounded-2xl bg-white/[0.03] hover:bg-white/[0.07] border border-white/10 hover:border-white/20 text-[#c4d4d6] hover:text-white font-bold text-xs tracking-wide transition-all duration-200 active:scale-95 flex items-center gap-1.5 shrink-0 cursor-pointer shadow-md hover:scale-[1.02]"
                title="联系作者 (添加微信)"
              >
                <MessageSquareHeart :size="14" class="text-rose-400 stroke-[2.2]" />
                <span>联系作者</span>
              </button>
              <button
                type="button"
                @click="showLogModal = true"
                class="h-9 sm:h-10 px-3.5 sm:px-4 rounded-xl sm:rounded-2xl bg-[#02c3b4]/10 hover:bg-[#02c3b4]/20 border border-[#02c3b4]/30 hover:border-[#02c3b4]/60 text-[#02c3b4] hover:text-white font-bold text-xs tracking-wide transition-all duration-200 active:scale-95 flex items-center gap-1.5 shrink-0 cursor-pointer shadow-[0_0_16px_rgba(2,195,180,0.2)] hover:scale-[1.02]"
                title="查看运行日志与一键复制诊断信息"
              >
                <Terminal :size="14" class="stroke-[2.2]" />
                <span>日志反馈</span>
              </button>
              <button
                v-if="gpuStatus && capsuleLabel"
                type="button"
                @click="handleGpuCapsuleClick"
                :class="capsuleClass"
                :title="gpuStatus.hardware.state === 'driver_too_old' ? gpuStatus.hardware.reason : '本机 GPU 硬件实测状态'"
              >
                <Zap :size="14" class="stroke-[2.2]" />
                <span>{{ capsuleLabel }}</span>
              </button>
            </div>
          </div>

          <!-- 右翼：Top 3 旗舰卡片流 -->
          <div class="lg:col-span-7 flex flex-col justify-center w-full min-w-0">
            <ChromaGrid
              :items="flagshipTools"
              @card-click="handleChromaClick"
            />
          </div>
        </section>

        <!-- 下半区：全能工具导航矩阵 -->
        <section id="tool-explorer-section" class="space-y-4 pt-2">
          <div class="flex flex-col md:flex-row md:items-center justify-between gap-3 border-b border-white/[0.06] pb-3">
            <div>
              <h2 class="text-base sm:text-lg font-bold text-white tracking-wide">全能工具导航矩阵</h2>
            </div>
            <div class="flex items-center gap-3 flex-wrap">
              <div class="flex items-center gap-1.5">
                <button
                  v-for="cat in categoryList"
                  :key="cat.id"
                  type="button"
                  @click="activeCategory = cat.id"
                  class="h-7 px-3 rounded-xl text-xs font-bold flex items-center gap-1 transition-all cursor-pointer select-none"
                  :class="activeCategory === cat.id ? 'bg-[#02c3b4]/15 border border-[#02c3b4]/50 text-[#02c3b4] shadow-[0_0_12px_rgba(2,195,180,0.2)]' : 'bg-white/[0.02] border border-white/[0.06] text-[#8b999b] hover:text-white hover:bg-white/[0.04]'"
                >
                  <component :is="cat.icon" :size="12" />
                  <span>{{ cat.label }}</span>
                </button>
              </div>

              <div class="relative w-full sm:w-[240px]">
                <Search :size="13" class="absolute left-3 top-1/2 -translate-y-1/2 text-[#8b999b]" />
                <input
                  v-model="searchQuery"
                  type="text"
                  placeholder="搜索全库算子..."
                  class="w-full h-8 pl-8 pr-3 bg-white/[0.02] border border-white/[0.08] hover:border-white/[0.15] focus:border-[#02c3b4]/50 focus:ring-1 focus:ring-[#02c3b4]/30 rounded-xl text-xs text-[#f5f5f3] outline-none transition-all placeholder-[#5b696b] backdrop-blur-md"
                />
              </div>
            </div>
          </div>

          <!-- 卡片网格 -->
          <div v-if="filteredTools.length > 0" class="grid grid-cols-1 sm:grid-cols-2 md:grid-cols-3 xl:grid-cols-4 gap-4">
            <article
              v-for="tool in filteredTools"
              :key="tool.id"
              @click="handleToolClick(tool)"
              class="group relative flex flex-col w-full min-w-0 p-2.5 rounded-[22px] overflow-hidden border border-white/10 hover:border-[#02c3b4]/60 bg-[#182022]/85 hover:bg-[#182022]/95 backdrop-blur-2xl transition-all duration-300 shadow-[0_12px_36px_rgba(0,0,0,0.35)] hover:shadow-[0_16px_48px_rgba(2,195,180,0.18)] cursor-pointer select-none"
            >
              <div v-if="tool.image" class="relative z-10 w-full aspect-[16/10] overflow-hidden rounded-[16px] border border-white/[0.08] bg-[#0a0f10]">
                <img
                  :src="tool.image"
                  :alt="tool.name"
                  loading="lazy"
                  class="w-full h-full object-cover group-hover:scale-[1.03] transition-transform duration-500 block select-none pointer-events-none"
                />
              </div>

              <div class="relative z-10 px-2 pt-2.5 pb-1 space-y-1 flex-1 flex flex-col justify-between">
                <div class="flex items-center justify-between">
                  <h3 class="text-sm sm:text-base font-black text-white tracking-tight group-hover:text-[#02c3b4] transition-colors truncate">
                    {{ tool.name }}
                  </h3>
                  <span class="text-[#02c3b4] font-bold text-sm opacity-0 group-hover:opacity-100 group-hover:translate-x-0.5 transition-all duration-200 shrink-0">
                    ➔
                  </span>
                </div>
                <p class="m-0 text-[11px] sm:text-[12px] text-[#8b999b] leading-relaxed group-hover:text-[#d1dddf] transition-colors line-clamp-1">
                  {{ tool.desc }}
                </p>
              </div>
            </article>
          </div>

          <div v-else class="py-10 text-center text-[#8b999b] border border-white/[0.04] rounded-2xl bg-white/[0.01]">
            <p class="text-xs">未找到与 "{{ searchQuery }}" 匹配的工具算子</p>
          </div>
        </section>
      </div>
    </div>

    <!-- 4. 🌟 联系作者 (微信二维码模态框) -->
    <FeedbackModal v-model:visible="showFeedbackModal" />

    <!-- 5. 🌟 日志反馈 (诊断信息一键复制 + 打开日志目录模态框) -->
    <LogReportModal v-model:visible="showLogModal" />
  </div>
</template>
