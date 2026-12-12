<script setup lang="ts">
import type { Overview } from '../api'
import { ZButton, ZSegmented, ZTag } from '@codex-proxy/ui'
import { ArrowLeft, RefreshCw } from '@lucide/vue'
import { ref } from 'vue'
import { api } from '../api'
import { dateTime } from '../format'
import DegradedSignOutPanel from './DegradedSignOutPanel.vue'
import GroupsPanel from './GroupsPanel.vue'

defineProps<{ overview: Overview | null }>()
const emit = defineEmits<{ back: [], changed: [] }>()
const tab = defineModel<'groups' | 'signout' | 'notify'>('tab', { default: 'groups' })

const tabs = [
  { label: '自动分组', value: 'groups' },
  { label: '降智自动登出', value: 'signout' },
  { label: '通知与运行', value: 'notify' },
]
const syncing = ref(false)
const testing = ref(false)
const notice = ref('')
const error = ref('')

async function syncBank() {
  syncing.value = true
  error.value = ''
  notice.value = ''
  try {
    await api.syncBank()
    notice.value = '指纹库已检查更新'
    emit('changed')
  }
  catch (e) { error.value = (e as Error).message }
  finally { syncing.value = false }
}
async function testTelegram() {
  testing.value = true
  error.value = ''
  notice.value = ''
  try {
    await api.testTelegram()
    notice.value = 'TG 测试通知已发送'
  }
  catch (e) { error.value = (e as Error).message }
  finally { testing.value = false }
}
</script>

<template>
  <div class="probe-detail-page">
    <header class="detail-header detail-header-bar">
      <ZButton variant="text" aria-label="返回列表" @click="emit('back')"><ArrowLeft class="size-4" aria-hidden="true" /> 返回列表</ZButton>
      <h1 class="m-0 text-lg font-semibold text-z-text">设置</h1>
      <span class="flex-1" />
      <ZSegmented v-model="tab" :options="tabs" aria-label="设置分类" />
    </header>

    <section v-if="tab === 'groups'" class="probe-detail-card">
      <GroupsPanel :overview="overview" @changed="emit('changed')" />
    </section>

    <section v-else-if="tab === 'signout'" class="probe-detail-card">
      <DegradedSignOutPanel :overview="overview" @changed="emit('changed')" />
    </section>

    <template v-else>
      <section class="probe-detail-card">
        <h2 class="settings-title">TG 状态通知</h2>
        <div class="settings-row">
          <span>通知开关</span>
          <ZTag size="small" :type="overview?.config.telegram_enabled ? overview.config.telegram_configured ? 'success' : 'warning' : 'default'">
            {{ overview?.config.telegram_enabled ? overview.config.telegram_configured ? '已开启' : '已开启，配置不完整' : '未开启' }}
          </ZTag>
          <span class="flex-1" />
          <ZButton size="small" :loading="testing" :disabled="!overview?.config.telegram_configured" @click="testTelegram">发送测试通知</ZButton>
        </div>
        <p class="settings-note">账号的测票当前判定在正常和异常（疑似、降智）之间切换时发送一条通知。在 CPR 的插件详情 → 设置里配置开关、Chat ID 和话题 ID，在敏感配置里填写 Bot Token；测试通知不受开关影响。</p>
      </section>

      <section class="probe-detail-card">
        <h2 class="settings-title">探测</h2>
        <div class="settings-row">
          <span>运行探测后台任务</span>
          <ZTag size="small" :type="overview?.config.probe_maintenance_enabled ? 'success' : 'default'">{{ overview?.config.probe_maintenance_enabled ? '已开启' : '未开启' }}</ZTag>
        </div>
        <div class="settings-row">
          <span>发出真实探测</span>
          <ZTag size="small" :type="overview?.config.probe_enabled ? 'success' : 'default'">{{ overview?.config.probe_enabled ? '已开启' : '未开启' }}</ZTag>
        </div>
        <div class="settings-row">
          <span>自动探测最短间隔</span>
          <span class="text-z-text-secondary">{{ overview ? `${overview.config.min_interval_minutes} 分钟` : '—' }}</span>
        </div>
        <p class="settings-note">在 CPR 的插件详情 → 设置里修改。自动测票要同时开启后台任务和真实探测；手动探测只需要开启真实探测。后台任务也负责凭据异常监控、自动分组、通知重试和指纹库同步。</p>
      </section>

      <section class="probe-detail-card">
        <h2 class="settings-title">ModelTrace 指纹库</h2>
        <div class="settings-row">
          <span>当前版本</span>
          <span v-if="overview" class="font-mono text-z-xs text-z-text-secondary">{{ overview.bank.commit.slice(0, 10) }} · {{ overview.bank.source === 'github' ? 'GitHub' : '内置' }} · {{ overview.bank.models.length }} 个模型</span>
          <span class="flex-1" />
          <ZButton size="small" :loading="syncing" @click="syncBank"><RefreshCw :size="14" aria-hidden="true" /> 立即同步</ZButton>
        </div>
        <p v-if="overview?.bank.checked_ms" class="settings-note">上次检查 {{ dateTime(overview.bank.checked_ms) }}，按“指纹库同步间隔”（{{ overview.config.fingerprint_sync_hours ? `${overview.config.fingerprint_sync_hours} 小时` : '已关闭' }}）自动同步。</p>
        <p v-if="overview?.bank.error" class="m-0 text-z-xs text-z-warning-text">{{ overview.bank.error }}</p>
      </section>
      <p v-if="notice" class="m-0 text-z-xs text-z-success" role="status">{{ notice }}</p>
      <p v-if="error" class="m-0 rounded-z bg-z-error-container px-3 py-2 text-z-sm text-z-error-on-container" role="alert">{{ error }}</p>
    </template>
  </div>
</template>
