<script setup lang="ts">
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
  PanelLeftOpen
} from 'lucide-vue-next';

const ui = useUIStore();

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
</script>

<template>
  <aside
    class="fixed left-3 top-3 bottom-3 bg-[#182022]/95 backdrop-blur-2xl rounded-[24px] shadow-[0_16px_48px_rgba(0,0,0,0.6)] flex flex-col pt-2.5 pb-3 z-50 transition-all duration-300 ease-in-out select-none border border-white/[0.08] overflow-hidden"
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
  </aside>
</template>
